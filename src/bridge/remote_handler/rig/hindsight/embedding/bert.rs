//! 固定 BAAI/bge-small-en-v1.5 的 BERT 前向计算。单句不补齐，不做批间注意力。
use ndarray::{Array1, Array2, Axis, Slice};
use safetensors::{Dtype, SafeTensors};
use tokenizers::{
    Tokenizer, TruncationParams,
    normalizers::{Lowercase, Sequence},
};

const WIDTH: usize = 384;
const HEAD: usize = 32;
const FF: usize = 1536;
const MAX_LEN: usize = 512;
type Matrix = Array2<f32>;
type Vector = Array1<f32>;

fn values(weights: &SafeTensors<'_>, name: &str, shape: &[usize]) -> Option<Vec<f32>> {
    let tensor = weights.tensor(name).ok()?;
    if tensor.dtype() != Dtype::F32 || tensor.shape() != shape {
        return None;
    }
    Some(
        tensor
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_le_bytes)
            .collect(),
    )
}

fn matrix(w: &SafeTensors<'_>, name: &str, rows: usize, cols: usize) -> Option<Matrix> {
    Matrix::from_shape_vec((rows, cols), values(w, name, &[rows, cols])?).ok()
}

struct Dense {
    weights: Matrix,
    bias: Vector,
}
impl Dense {
    fn load(w: &SafeTensors<'_>, name: &str, input: usize, output: usize) -> Option<Self> {
        Some(Self {
            weights: matrix(w, &format!("{name}.weight"), output, input)?,
            bias: Vector::from(values(w, &format!("{name}.bias"), &[output])?),
        })
    }
    fn apply(&self, x: &Matrix) -> Matrix {
        let mut y = x.dot(&self.weights.t());
        y += &self.bias;
        y
    }
}

struct LayerNorm {
    scale: Vector,
    bias: Vector,
}
impl LayerNorm {
    fn load(w: &SafeTensors<'_>, name: &str) -> Option<Self> {
        Some(Self {
            scale: Vector::from(values(w, &format!("{name}.weight"), &[WIDTH])?),
            bias: Vector::from(values(w, &format!("{name}.bias"), &[WIDTH])?),
        })
    }
    fn apply(&self, x: &mut Matrix) {
        for mut row in x.rows_mut() {
            let mean = row.sum() / WIDTH as f32;
            row -= mean;
            let inv = (row.dot(&row) / WIDTH as f32 + 1e-12).sqrt().recip();
            row *= inv;
            row *= &self.scale;
            row += &self.bias;
        }
    }
}

struct Layer {
    query: Dense,
    key: Dense,
    value: Dense,
    attention: Dense,
    attention_norm: LayerNorm,
    intermediate: Dense,
    output: Dense,
    norm: LayerNorm,
}
impl Layer {
    fn load(w: &SafeTensors<'_>, id: usize) -> Option<Self> {
        let prefix = format!("encoder.layer.{id}");
        let proj = |name: &str| Dense::load(w, &format!("{prefix}.attention.{name}"), WIDTH, WIDTH);
        Some(Self {
            query: proj("self.query")?,
            key: proj("self.key")?,
            value: proj("self.value")?,
            attention: proj("output.dense")?,
            attention_norm: LayerNorm::load(w, &format!("{prefix}.attention.output.LayerNorm"))?,
            intermediate: Dense::load(w, &format!("{prefix}.intermediate.dense"), WIDTH, FF)?,
            output: Dense::load(w, &format!("{prefix}.output.dense"), FF, WIDTH)?,
            norm: LayerNorm::load(w, &format!("{prefix}.output.LayerNorm"))?,
        })
    }
    fn forward(&self, x: &mut Matrix) {
        let q = self.query.apply(x);
        let k = self.key.apply(x);
        let v = self.value.apply(x);
        let mut context = Matrix::zeros(x.dim());
        for offset in (0..WIDTH).step_by(HEAD) {
            let head = Slice::from(offset..offset + HEAD);
            let mut scores = q
                .slice_axis(Axis(1), head)
                .dot(&k.slice_axis(Axis(1), head).t());
            scores /= (HEAD as f32).sqrt();
            for mut row in scores.rows_mut() {
                let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                row.mapv_inplace(|x| (x - max).exp());
                let sum = row.sum();
                row /= sum;
            }
            context
                .slice_axis_mut(Axis(1), head)
                .assign(&scores.dot(&v.slice_axis(Axis(1), head)));
        }
        *x += &self.attention.apply(&context);
        self.attention_norm.apply(x);
        let mut ff = self.intermediate.apply(x);
        ff.mapv_inplace(|v| 0.5 * v * (1.0 + libm::erff(v * std::f32::consts::FRAC_1_SQRT_2)));
        *x += &self.output.apply(&ff);
        self.norm.apply(x);
    }
}

pub(super) struct Bert {
    tokenizer: Tokenizer,
    words: Matrix,
    positions: Matrix,
    types: Matrix,
    norm: LayerNorm,
    layers: Vec<Layer>,
}
impl Bert {
    pub(super) fn load(raw: &[u8], tokenizer: &[u8]) -> Option<Self> {
        let mut tokenizer = Tokenizer::from_bytes(tokenizer).ok()?;
        // SentenceTransformers 6.3 将 do_lower_case 插入归一化器，保留特殊标记识别。
        let base = tokenizer.get_normalizer()?.clone();
        tokenizer
            .with_normalizer(Some(Sequence::new(vec![Lowercase.into(), base])))
            .ok()?;
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: MAX_LEN,
                ..Default::default()
            }))
            .ok()?;
        let w = SafeTensors::deserialize(raw).ok()?;
        Some(Self {
            tokenizer,
            words: matrix(&w, "embeddings.word_embeddings.weight", 30522, WIDTH)?,
            positions: matrix(&w, "embeddings.position_embeddings.weight", MAX_LEN, WIDTH)?,
            types: matrix(&w, "embeddings.token_type_embeddings.weight", 2, WIDTH)?,
            norm: LayerNorm::load(&w, "embeddings.LayerNorm")?,
            layers: (0..12).map(|i| Layer::load(&w, i)).collect::<Option<_>>()?,
        })
    }

    pub(super) fn encode(&self, text: &str) -> Option<Vec<f32>> {
        let encoding = self.tokenizer.encode(text, true).ok()?;
        let ids = encoding.get_ids();
        if ids.is_empty() || ids.len() > MAX_LEN {
            return None;
        }
        let mut x = Matrix::zeros((ids.len(), WIDTH));
        for (i, &id) in ids.iter().enumerate() {
            if id as usize >= self.words.nrows() {
                return None;
            }
            let mut row = x.row_mut(i);
            row.assign(&self.words.row(id as usize));
            row += &self.types.row(0);
            row += &self.positions.row(i);
        }
        self.norm.apply(&mut x);
        for layer in &self.layers {
            layer.forward(&mut x);
        }
        let cls = x.row(0);
        let norm = cls.dot(&cls).sqrt();
        if !norm.is_finite() || norm == 0.0 {
            return None;
        }
        Some((&cls / norm).to_vec())
    }
}
