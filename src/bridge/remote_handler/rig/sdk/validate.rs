//! Rig SDK 0.47.2 的工具参数校验器，源提交 681638ff4d5d9dc84b115568947da9396a055a5c。
//! 从 crates/rig-core/src/tool/{validate,decode}.rs 和 json_utils.rs 提取，保留数值比较和校验逻辑。
// Copyright (c) 2024, Playgrounds Analytics Inc.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
use std::sync::LazyLock;
use std::{cmp::Ordering, fmt};

use serde_json::{Map, Number, Value};

/// The numeric order of two JSON numbers, exact: integers compare as
/// integers and an integer against a float rounds neither, so `5` equals
/// `5.0` but `2^53 + 1` does not equal `2^53` as a float. With serde_json's
/// `arbitrary_precision`, numbers compare by their literal's decimal value.
fn compare_numbers(a: &serde_json::Number, b: &serde_json::Number) -> Option<Ordering> {
    if holds_literals() {
        return Some(compare_literals(&a.to_string(), &b.to_string()));
    }
    let integer = |n: &serde_json::Number| {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
    };
    match (integer(a), integer(b)) {
        (Some(a), Some(b)) => Some(a.cmp(&b)),
        (Some(a), None) => compare_integer_float(a, b.as_f64()?),
        (None, Some(b)) => compare_integer_float(b, a.as_f64()?).map(Ordering::reverse),
        (None, None) => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// Whether a [`serde_json::Number`] keeps the literal it was read from, as
/// it does with `arbitrary_precision`, which a dependent crate can turn on.
fn holds_literals() -> bool {
    static HOLDS: LazyLock<bool> = LazyLock::new(|| {
        serde_json::from_str::<serde_json::Number>("1.50").is_ok_and(|n| n.to_string() == "1.50")
    });
    *HOLDS
}

/// A JSON number literal as `sign * 0.digits * 10^(exponent + shift)`.
/// `digits` has no leading or trailing zero, so one value has one form. The
/// exponent stays text, since a literal's can be any length.
struct Literal<'a> {
    sign: i8,
    exponent_sign: i128,
    exponent: &'a str,
    shift: i128,
    digits: String,
}

impl<'a> Literal<'a> {
    fn new(text: &'a str) -> Self {
        let (sign, text) = text.strip_prefix('-').map_or((1, text), |text| (-1, text));
        let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, ""));
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = format!("{whole}{fraction}");
        let digits = digits.trim_start_matches('0');
        let (exponent_sign, exponent) = match exponent.strip_prefix('-') {
            Some(exponent) => (-1, exponent),
            None => (1, exponent.trim_start_matches('+')),
        };
        let zero = digits.is_empty();
        Self {
            sign: if zero { 0 } else { sign },
            exponent_sign,
            exponent: if zero { "" } else { exponent },
            shift: if zero {
                0
            } else {
                digits.len() as i128 - fraction.len() as i128
            },
            digits: digits.trim_end_matches('0').to_owned(),
        }
    }

    /// This exponent's signed decimal digits, left-padded to `width`.
    fn exponent_digits(&self, width: usize) -> impl Iterator<Item = i128> {
        let padding = std::iter::repeat_n(0, width.saturating_sub(self.exponent.len()));
        let digits = self.exponent.chars().filter_map(|digit| digit.to_digit(10));
        padding
            .chain(digits)
            .map(|digit| i128::from(digit) * self.exponent_sign)
    }

    /// This exponent minus `other`'s, held at a size no `shift` can reach
    /// once past it: each further digit only moves it further away.
    fn exponent_gap(&self, other: &Self) -> i128 {
        const FAR: i128 = 1_000_000_000_000_000_000_000_000_000_000_000_000;
        let width = self.exponent.len().max(other.exponent.len());
        let digits = self
            .exponent_digits(width)
            .zip(other.exponent_digits(width));
        digits.fold(0, |gap, (a, b)| (gap * 10 + a - b).clamp(-FAR, FAR))
    }
}

/// Two JSON number literals in the order of their exact decimal values.
fn compare_literals(a: &str, b: &str) -> Ordering {
    let (a, b) = (Literal::new(a), Literal::new(b));
    a.sign.cmp(&b.sign).then_with(|| {
        let power = a.exponent_gap(&b) + a.shift - b.shift;
        let magnitude = power.cmp(&0).then_with(|| a.digits.cmp(&b.digits));
        if a.sign < 0 {
            magnitude.reverse()
        } else {
            magnitude
        }
    })
}

/// `integer` against `float` without rounding. Inside `i128`'s range a
/// float's whole part converts exactly. The bound is a literal because
/// `i128::MAX as f64` rounds up to it.
fn compare_integer_float(integer: i128, float: f64) -> Option<Ordering> {
    const LIMIT: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    if float < -LIMIT {
        return Some(Ordering::Greater);
    }
    if float >= LIMIT {
        return Some(Ordering::Less);
    }
    match integer.cmp(&(float.trunc() as i128)) {
        Ordering::Equal => 0.0_f64.partial_cmp(&float.fract()),
        unequal => Some(unequal),
    }
}

/// The whole number a JSON number is: an integer, or a float with no
/// fraction that a 64-bit integer holds exactly, such as `30.0`. What
/// counts as an integer, for the schema check and for decoding alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whole {
    Signed(i64),
    Unsigned(u64),
}

/// The [`Whole`] number `number` is, if it is one.
fn whole(number: &Number) -> Option<Whole> {
    if let Some(unsigned) = number.as_u64() {
        return Some(Whole::Unsigned(unsigned));
    }
    if let Some(signed) = number.as_i64() {
        return Some(Whole::Signed(signed));
    }
    let float = number.as_f64().filter(|float| float.fract() == 0.0)?;
    // Both bounds are powers of two, exact in an `f64`, so each cast below
    // is of a whole number inside the integer's range, and exact.
    if (0.0..18_446_744_073_709_551_616.0).contains(&float) {
        Some(Whole::Unsigned(float as u64))
    } else if (-9_223_372_036_854_775_808.0..0.0).contains(&float) {
        Some(Whole::Signed(float as i64))
    } else {
        None
    }
}

/// Where a value does not fit a schema, and how.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in super::super) struct Problem {
    /// A JSON pointer to the value, such as `/edits/0/old_text`; empty for
    /// the whole value.
    pub at: String,
    /// What is wrong there, such as `expected a string, got a number`.
    pub what: String,
}

impl fmt::Display for Problem {
    /// `at: what`, or `what` alone for the whole value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.at.is_empty() {
            f.write_str(&self.what)
        } else {
            write!(f, "{}: {}", self.at, self.what)
        }
    }
}

/// Checks `value` against `schema`: `Ok` when it fits; otherwise every
/// problem, in document order. The [module docs](self) list what is
/// checked.
pub(in super::super) fn validate(schema: &Value, value: &Value) -> Result<(), Vec<Problem>> {
    let problems = Validator { root: schema }.check(schema, value, "", &[]);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Checks values against subschemas of `root`, which `$ref`s resolve in.
struct Validator<'s> {
    root: &'s Value,
}

impl<'s> Validator<'s> {
    /// The problems of `value`, at pointer `at`, against `schema`. `refs`
    /// are the references already followed at this value, so a loop of
    /// them ends.
    fn check(&self, schema: &'s Value, value: &Value, at: &str, refs: &[&'s str]) -> Vec<Problem> {
        let schema = match schema {
            Value::Object(schema) => schema,
            Value::Bool(false) => return vec![problem(at, "no value is allowed here")],
            _ => return Vec::new(),
        };
        let mut problems = Vec::new();
        if let Some(Value::String(reference)) = schema.get("$ref")
            && !refs.contains(&reference.as_str())
            && let Some(target) = self.resolve(reference)
        {
            let mut followed = refs.to_vec();
            followed.push(reference);
            problems.extend(self.check(target, value, at, &followed));
        }
        if let Some(types) = schema.get("type")
            && !fits_type(types, value)
        {
            problems.push(problem(
                at,
                format!(
                    "expected {}, got {}",
                    expected(types),
                    got(names_integer(types), value)
                ),
            ));
            return problems;
        }
        if let Some(Value::Array(allowed)) = schema.get("enum")
            && !allowed.iter().any(|it| same(it, value))
        {
            let allowed: Vec<String> = allowed.iter().map(Value::to_string).collect();
            let what = format!(
                "expected one of {}, got {}",
                allowed.join(", "),
                shown(value)
            );
            problems.push(problem(at, what));
        }
        if let Some(constant) = schema.get("const")
            && !same(constant, value)
        {
            problems.push(problem(
                at,
                format!("expected {constant}, got {}", shown(value)),
            ));
        }
        match value {
            Value::Object(fields) => problems.extend(self.object(schema, fields, at)),
            Value::Array(items) => problems.extend(self.array(schema, items, at)),
            Value::String(text) => {
                let length = text.chars().count();
                problems.extend(count(
                    schema,
                    "minLength",
                    "maxLength",
                    "character",
                    length,
                    at,
                ));
            }
            Value::Number(number) => problems.extend(bounds(schema, number, at)),
            Value::Null | Value::Bool(_) => {}
        }
        if let Some(Value::Array(all)) = schema.get("allOf") {
            for alternative in all {
                problems.extend(self.check(alternative, value, at, refs));
            }
        }
        if let Some(Value::Array(any)) = schema.get("anyOf") {
            let results: Vec<_> = any
                .iter()
                .map(|it| self.check(it, value, at, refs))
                .collect();
            if !results.iter().any(Vec::is_empty) {
                problems.extend(closest(any, results, value, at, "anyOf"));
            }
        }
        if let Some(Value::Array(one)) = schema.get("oneOf") {
            let results: Vec<_> = one
                .iter()
                .map(|it| self.check(it, value, at, refs))
                .collect();
            match results.iter().filter(|it| it.is_empty()).count() {
                0 => problems.extend(closest(one, results, value, at, "oneOf")),
                1 => {}
                fitting => problems.push(problem(
                    at,
                    format!("fits {fitting} of its `oneOf` alternatives, not exactly one"),
                )),
            }
        }
        problems
    }

    /// The problems of an object's fields: each against its property's
    /// schema or `additionalProperties`, then each required one missing. A
    /// `null` for a declared property it does not require counts as absent,
    /// as serde reads an `Option`.
    fn object(
        &self,
        schema: &'s Map<String, Value>,
        fields: &Map<String, Value>,
        at: &str,
    ) -> Vec<Problem> {
        let mut problems = Vec::new();
        let properties = schema.get("properties").and_then(Value::as_object);
        let additional = schema
            .get("additionalProperties")
            .filter(|_| !schema.contains_key("patternProperties"));
        let required: Vec<&str> = match schema.get("required") {
            Some(Value::Array(required)) => required.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for (key, field) in fields {
            let at = child(at, key);
            match (
                properties.and_then(|declared| declared.get(key)),
                additional,
            ) {
                (Some(_), _) if field.is_null() && !required.contains(&key.as_str()) => {}
                (Some(property), _) => problems.extend(self.check(property, field, &at, &[])),
                (None, Some(Value::Bool(false))) => {
                    let allowed: Vec<String> = properties
                        .into_iter()
                        .flat_map(Map::keys)
                        .map(|name| format!("`{name}`"))
                        .collect();
                    let what = if allowed.is_empty() {
                        "not allowed: no keys are".to_owned()
                    } else {
                        format!("not allowed; the keys are {}", allowed.join(", "))
                    };
                    problems.push(problem(&at, what));
                }
                (None, Some(additional)) => {
                    problems.extend(self.check(additional, field, &at, &[]))
                }
                (None, None) => {}
            }
        }
        for name in required {
            if !fields.contains_key(name) {
                problems.push(problem(&child(at, name), "missing"));
            }
        }
        problems
    }

    /// The problems of an array's items, by position (`prefixItems`, or a
    /// draft-07 `items` list) and then each against `items`, and of its
    /// length.
    fn array(&self, schema: &'s Map<String, Value>, items: &[Value], at: &str) -> Vec<Problem> {
        let mut problems = count(schema, "minItems", "maxItems", "item", items.len(), at);
        let (prefix, rest) = match (schema.get("prefixItems"), schema.get("items")) {
            (Some(Value::Array(prefix)), rest) => (prefix.as_slice(), rest),
            (_, Some(Value::Array(prefix))) => (prefix.as_slice(), None),
            (_, rest) => (&[][..], rest),
        };
        for (index, item) in items.iter().enumerate() {
            let subschema = prefix
                .get(index)
                .or_else(|| rest.filter(|_| index >= prefix.len()));
            if let Some(subschema) = subschema {
                problems.extend(self.check(subschema, item, &child(at, &index.to_string()), &[]));
            }
        }
        problems
    }

    /// The subschema a local `$ref` (`#` or `#/a/b`) points to.
    fn resolve(&self, reference: &str) -> Option<&'s Value> {
        let pointer = reference.strip_prefix('#')?;
        if pointer.is_empty() {
            Some(self.root)
        } else if pointer.starts_with('/') {
            self.root.pointer(pointer)
        } else {
            None
        }
    }
}

/// When no alternative of `anyOf`/`oneOf` fits: the types they expect, if
/// none is of `value`'s type; else the problems of the alternative that
/// failed only inside the value and had the fewest; else that none fits.
fn closest(
    alternatives: &[Value],
    results: Vec<Vec<Problem>>,
    value: &Value,
    at: &str,
    keyword: &str,
) -> Vec<Problem> {
    let types: Option<Vec<&Value>> = alternatives
        .iter()
        .map(|alternative| {
            alternative
                .get("type")
                .filter(|types| !fits_type(types, value))
        })
        .collect();
    if let Some(types) = types.filter(|types| !types.is_empty()) {
        let integer = types.iter().any(|types| names_integer(types));
        let names: Vec<String> = types.into_iter().map(expected).collect();
        return vec![problem(
            at,
            format!(
                "expected {}, got {}",
                names.join(" or "),
                got(integer, value)
            ),
        )];
    }
    results
        .into_iter()
        .filter(|problems| problems.iter().all(|it| it.at.len() > at.len()))
        .min_by_key(Vec::len)
        .unwrap_or_else(|| {
            vec![problem(
                at,
                format!("fits none of its `{keyword}` alternatives"),
            )]
        })
}

/// The problems of a length, in `unit`s, against `schema`'s `min` and
/// `max` keywords. A limit is a count: `2` or `2.0`; any other value
/// (`2.5`, `-1`, `"2"`) is no limit.
fn count(
    schema: &Map<String, Value>,
    min: &str,
    max: &str,
    unit: &str,
    length: usize,
    at: &str,
) -> Vec<Problem> {
    let limit = |key| match schema.get(key).and_then(Value::as_number).and_then(whole) {
        Some(Whole::Unsigned(limit)) => Some(limit),
        _ => None,
    };
    let plural = |n: u64| {
        if n == 1 {
            format!("{n} {unit}")
        } else {
            format!("{n} {unit}s")
        }
    };
    let length = u64::try_from(length).unwrap_or(u64::MAX);
    let mut problems = Vec::new();
    if let Some(min) = limit(min).filter(|min| length < *min) {
        problems.push(problem(
            at,
            format!("expected at least {}, got {length}", plural(min)),
        ));
    }
    if let Some(max) = limit(max).filter(|max| length > *max) {
        problems.push(problem(
            at,
            format!("expected at most {}, got {length}", plural(max)),
        ));
    }
    problems
}

/// The problems of a number against `schema`'s bounds.
fn bounds(schema: &Map<String, Value>, number: &Number, at: &str) -> Vec<Problem> {
    type BoundCheck = (&'static str, &'static str, fn(Ordering) -> bool);
    let checks: [BoundCheck; 4] = [
        ("minimum", "at least", Ordering::is_ge),
        ("maximum", "at most", Ordering::is_le),
        ("exclusiveMinimum", "more than", Ordering::is_gt),
        ("exclusiveMaximum", "less than", Ordering::is_lt),
    ];
    checks
        .into_iter()
        .filter_map(|(key, words, fits)| {
            let bound = schema.get(key)?.as_number()?;
            let fit = compare_numbers(number, bound).is_none_or(fits);
            (!fit).then(|| problem(at, format!("expected {words} {bound}, got {number}")))
        })
        .collect()
}

/// Whether `value` is of the type `types` names, or one of those it lists.
/// An unknown type name accepts.
fn fits_type(types: &Value, value: &Value) -> bool {
    let is = |name: &str| match name {
        "string" => value.is_string(),
        "integer" => value.as_number().is_some_and(integral),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    };
    match types {
        Value::String(name) => is(name),
        Value::Array(names) => names.iter().filter_map(Value::as_str).any(is),
        _ => true,
    }
}

/// The type `types` names, or those it lists, as words: `a string or null`.
fn expected(types: &Value) -> String {
    let word = |name: &str| match name {
        "string" | "number" | "boolean" => format!("a {name}"),
        "integer" | "array" | "object" => format!("an {name}"),
        _ => name.to_owned(),
    };
    match types {
        Value::String(name) => word(name),
        Value::Array(names) => {
            let words: Vec<String> = names.iter().filter_map(Value::as_str).map(word).collect();
            words.join(" or ")
        }
        other => other.to_string(),
    }
}

/// Whether `types` (a name or a list of them) names `integer`.
fn names_integer(types: &Value) -> bool {
    match types {
        Value::String(name) => name == "integer",
        Value::Array(names) => names.iter().any(|name| name == "integer"),
        _ => false,
    }
}

/// [`kind`] for a value where an `integer` was or was not expected: a
/// whole number out of its range says so only where one was.
fn got(integer: bool, value: &Value) -> &'static str {
    match value {
        Value::Number(number)
            if integer
                && !integral(number)
                && number.as_f64().is_some_and(|n| n.fract() == 0.0) =>
        {
            "a number out of an integer's range"
        }
        value => kind(value),
    }
}

/// `value`'s type as words, for a problem's "got".
fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(number) if number.as_f64().is_some_and(|n| n.fract() == 0.0) => "a number",
        Value::Number(_) => "a number with a fraction",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// `value` itself when it is short to quote, else its type.
fn shown(value: &Value) -> String {
    match value {
        Value::Array(_) | Value::Object(_) => kind(value).to_owned(),
        Value::String(text) if text.chars().count() > 40 => kind(value).to_owned(),
        scalar => scalar.to_string(),
    }
}

/// Whether a number is an integer ([`whole`]): `1` and `1.0` are, `1.5`
/// and `1e30` are not.
fn integral(number: &Number) -> bool {
    whole(number).is_some()
}

/// Equality as JSON Schema means it, where `1` and `1.0` are the same
/// number.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => {
            a == b || compare_numbers(a, b) == Some(Ordering::Equal)
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| same(a, b)))
        }
        (a, b) => a == b,
    }
}

/// The pointer to `key` inside the value at `at`.
fn child(at: &str, key: &str) -> String {
    format!("{at}/{}", key.replace('~', "~0").replace('/', "~1"))
}

fn problem(at: &str, what: impl Into<String>) -> Problem {
    Problem {
        at: at.to_owned(),
        what: what.into(),
    }
}

#[cfg(test)]
mod tests;
