//! 工作站主动开启的模型发现。只在当前请求中借用本机授权，不复制凭据到状态目录或手机。
use super::{Provider, key};
use crate::frames::ModelOption;
use rig_core::{
    catalog::Catalog,
    providers::{
        openai::{OpenAIConfig, Route},
        registry::{ProviderConfig, ProviderId},
    },
};
use serde::Deserialize;
use std::{collections::BTreeMap, fs::File, io::Read, os::unix::fs::MetadataExt, path::Path};

#[derive(Default)]
pub(super) struct Directory {
    options: Vec<ModelOption>,
    providers: BTreeMap<String, ProviderConfig>,
}

fn private_dir(root: &Path) -> bool {
    root.is_absolute()
        && root.symlink_metadata().is_ok_and(|m| {
            m.is_dir() && m.uid() == rustix::process::geteuid().as_raw() && m.mode() & 0o077 == 0
        })
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    use rustix::fs::{Mode, OFlags, open};
    let file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .ok()?,
    );
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o022 != 0
        || meta.len() > 1024 * 1024
    {
        return None;
    }
    serde_json::from_reader(std::io::BufReader::new(file.take(1024 * 1024 + 1))).ok()
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    default_provider: String,
    default_model: String,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Profile {
    base_url: String,
    api: String,
    api_key: String,
    models: Vec<Model>,
}
#[derive(Deserialize)]
struct Model {
    id: String,
    #[serde(default)]
    api: String,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Profiles {
    providers: BTreeMap<String, Profile>,
}
#[derive(Deserialize)]
struct Auth {
    r#type: String,
    #[serde(default)]
    key: String,
}

// 不执行 Pi 的 !command，也不允许配置文件引用 Bridge 的任意环境变量。
fn literal(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 4096
        && !s.starts_with('!')
        && s.bytes().all(|b| b.is_ascii_graphic())
        && !s
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn profile_config(
    name: &str,
    p: &Profile,
    gateways: &BTreeMap<String, String>,
) -> Option<ProviderConfig> {
    let secret = p.api_key.as_str();
    if !literal(secret) {
        return None;
    }
    if let Some(endpoint) = gateways.get(name) {
        let uri: rig_core::http_client::Uri = endpoint.parse().ok()?;
        if p.api != "openai-completions"
            || p.base_url.trim_end_matches('/') != endpoint
            || uri.scheme_str() != Some("https")
            || uri.host()?.is_empty()
            || uri.authority()?.as_str().contains('@')
            || uri.query().is_some()
            || !uri
                .path()
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/-._".contains(&c))
        {
            return None;
        }
        return Some(
            ProviderConfig::OpenAi(OpenAIConfig::new(secret.to_owned()).with_route(Route::Chat))
                .with_base_url(endpoint.clone()),
        );
    }
    let config = Provider::preset(name, secret.to_owned())?;
    if !p.base_url.is_empty()
        && p.base_url.trim_end_matches('/') != config.base_url().trim_end_matches('/')
    {
        return None;
    }
    match (p.api.as_str(), config) {
        ("openai-completions", ProviderConfig::OpenAi(c)) => {
            Some(ProviderConfig::OpenAi(c.with_route(Route::Chat)))
        }
        ("", c)
        | ("anthropic-messages", c @ ProviderConfig::Anthropic(_))
        | ("google-generative-ai", c @ ProviderConfig::Gemini(_)) => Some(c),
        _ => None,
    }
}

impl Directory {
    pub(super) fn discover() -> Self {
        let mut directory = Self::default();
        if let (Ok(selection), Some(file)) = (
            std::env::var("DOCKLET_RIG_MODEL"),
            std::env::var_os("DOCKLET_RIG_API_KEY_FILE"),
        ) && let Some((name, model)) = selection.split_once('/')
            && let Some(p) = key(Path::new(&file)).and_then(|s| Provider::new(&selection, s))
        {
            directory.add(name, name, model, true);
            directory.providers.insert(name.to_owned(), p.config);
        }
        if let Some(path) = std::env::var_os("DOCKLET_RIG_PI_DIR") {
            let gateways = std::env::var("DOCKLET_RIG_PI_GATEWAYS")
                .ok()
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or_default();
            directory.pi(Path::new(&path), &gateways);
        }
        directory
    }

    fn add(&mut self, source: &str, vendor: &str, model: &str, current: bool) {
        if !super::valid_model(model) || self.options.len() >= 256 {
            return;
        }
        let id = format!("{source}/{model}");
        if self.options.iter().any(|o| o.id == id) {
            return;
        }
        self.options.push(ModelOption {
            id,
            provider: vendor.into(),
            name: model.into(),
            current,
            ..Default::default()
        });
    }

    fn pi(&mut self, root: &Path, gateways: &BTreeMap<String, String>) {
        if !private_dir(root) {
            return;
        }
        let settings = read::<Settings>(&root.join("settings.json")).unwrap_or_default();
        let mut profiles = read::<Profiles>(&root.join("models.json"))
            .unwrap_or_default()
            .providers;
        let auth = read::<BTreeMap<String, Auth>>(&root.join("auth.json")).unwrap_or_default();
        for (vendor, item) in auth {
            if item.r#type == "api_key" && literal(&item.key) && !gateways.contains_key(&vendor) {
                let profile = profiles.entry(vendor).or_default();
                if profile.api_key.is_empty() {
                    profile.api_key = item.key
                }
            }
        }
        let default = self.options.is_empty();
        for (vendor, profile) in profiles {
            if vendor.is_empty()
                || vendor.len() > 48
                || !vendor
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            {
                continue;
            }
            let Some(config) = profile_config(&vendor, &profile, gateways) else {
                continue;
            };
            let source = format!("pi:{vendor}");
            let mut add = |id: &str| {
                self.add(
                    &source,
                    &vendor,
                    id,
                    default && settings.default_provider == vendor && settings.default_model == id,
                )
            };
            if profile.models.is_empty() && !gateways.contains_key(&vendor) {
                if let Some(id) = ProviderId::catalog(&vendor) {
                    for spec in Catalog::builtin()
                        .iter()
                        .filter(|s| s.provider == id && s.tools && !s.deprecated)
                        .take(64)
                    {
                        add(&spec.id);
                    }
                }
            } else {
                for m in profile
                    .models
                    .iter()
                    .filter(|m| m.api.is_empty() || m.api == profile.api)
                    .take(128)
                {
                    add(&m.id)
                }
            }
            self.providers.insert(source, config);
        }
    }

    pub(super) fn options(self) -> Vec<ModelOption> {
        self.options
    }

    pub(super) fn resolve(mut self, selected: &str) -> Option<Provider> {
        let option = self.options.iter().find(|o| {
            if selected.is_empty() {
                o.current && !o.id.starts_with("pi:")
            } else {
                o.id == selected
            }
        })?;
        let (source, model) = option.id.split_once('/')?;
        let config = self.providers.remove(source)?;
        Provider::from_config(model, config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::DirBuilderExt};
    #[test]
    fn gateway_matches_user_pin_and_only_exposes_model_names()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "rig-discovery-{:x}",
            getrandom::u64().map_err(|_| "random")?
        ));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        fs::write(
            root.join("models.json"),
            r#"{"providers":{"gateway":{"api":"openai-completions","baseUrl":"https://models.example/v1","apiKey":"synthetic-test","models":[{"id":"vendor/flash"},{"id":"vendor/flash"},{"id":"../bad"}]},"openai":{"apiKey":"!echo secret","models":[{"id":"bad"}]}}}"#,
        )?;
        fs::write(
            root.join("settings.json"),
            r#"{"defaultProvider":"gateway","defaultModel":"vendor/flash"}"#,
        )?;
        fs::write(
            root.join("auth.json"),
            r#"{"google":{"type":"oauth","access":"never-use"}}"#,
        )?;
        let directory = |url: &str| {
            let mut d = Directory::default();
            d.pi(&root, &BTreeMap::from([("gateway".into(), url.into())]));
            d
        };
        for url in [
            "http://models.example/v1",
            "https://other.example/v1",
            "https://models.example/v2",
        ] {
            assert!(directory(url).options.is_empty());
        }
        let d = directory("https://models.example/v1");
        assert_eq!(d.options.len(), 1);
        let option = &d.options[0];
        assert_eq!(option.id, "pi:gateway/vendor/flash");
        assert!(option.current);
        assert!(!format!("{option:?}").contains("synthetic-test"));
        assert!(!format!("{option:?}").contains("models.example"));
        assert!(directory("https://models.example/v1").resolve("").is_none());
        let p = d
            .resolve("pi:gateway/vendor/flash")
            .ok_or("imported model missing")?;
        assert_eq!(p.model, "vendor/flash");
        assert_eq!(p.origin.host(), Some("models.example"));
        assert!(matches!(p.config,ProviderConfig::OpenAi(c) if c.completion_route()==Route::Chat));
        assert!(
            directory("https://models.example/v1")
                .resolve("openai/bad")
                .is_none()
        );
        fs::write(
            root.join("auth.json"),
            r#"{"deepseek":{"type":"api_key","key":"test-secret"}}"#,
        )?;
        let d = directory("https://models.example/v1");
        assert!(d.options.iter().any(|m| m.provider == "deepseek"));
        fs::remove_file(root.join("models.json"))?;
        assert!(
            directory("https://models.example/v1")
                .resolve("pi:gateway/vendor/flash")
                .is_none()
        );
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        assert!(directory("https://models.example/v1").options.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
