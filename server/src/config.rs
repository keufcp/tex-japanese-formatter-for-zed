use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FormatterConfig {
    pub enabled: bool,
    pub format_on_save: bool,
    pub target_languages: Vec<String>,
    /// Top-level frontmatter keys whose values are left untouched.
    pub frontmatter_exclude_keys: Vec<String>,
}

impl Default for FormatterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            format_on_save: true,
            target_languages: vec!["latex".to_string()],
            frontmatter_exclude_keys: Vec::new(),
        }
    }
}

const KNOWN_KEYS: [&str; 4] = [
    "enabled",
    "formatOnSave",
    "targetLanguages",
    "frontmatterExcludeKeys",
];

impl FormatterConfig {
    /// Builds a config from either the settings object itself or a value that
    /// wraps it in a `settings` field. Missing fields take their defaults.
    ///
    /// Returns `Ok(None)` if the value is not an object or contains none of
    /// the known keys (e.g. `{}`), so that such a value does not silently
    /// reset the current config to the defaults. Returns an error if a known
    /// key has a value of the wrong type.
    pub fn from_value(value: &serde_json::Value) -> Result<Option<Self>, serde_json::Error> {
        let Some(object) = settings_object(value) else {
            return Ok(None);
        };
        if !KNOWN_KEYS.iter().any(|key| object.contains_key(*key)) {
            return Ok(None);
        }
        serde_json::from_value(serde_json::Value::Object(object.clone())).map(Some)
    }

    /// The keys of the settings object that are not known settings, such as
    /// misspelled ones. Serde ignores them when reading the config.
    pub fn unknown_keys(value: &serde_json::Value) -> Vec<String> {
        let mut keys: Vec<String> = settings_object(value)
            .map(|object| {
                object
                    .keys()
                    .filter(|key| !KNOWN_KEYS.contains(&key.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        keys.sort();
        keys
    }
}

/// The settings object itself, or the object in its `settings` field.
fn settings_object(
    value: &serde_json::Value,
) -> Option<&serde_json::Map<String, serde_json::Value>> {
    match value.get("settings") {
        Some(inner) if inner.is_object() => inner.as_object(),
        _ => value.as_object(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let config = FormatterConfig::from_value(&json!({ "targetLanguages": ["mdx"] }))
            .unwrap()
            .unwrap();
        assert!(config.enabled);
        assert!(config.format_on_save);
        assert_eq!(config.target_languages, vec!["mdx"]);
        assert!(config.frontmatter_exclude_keys.is_empty());
    }

    #[test]
    fn reads_wrapped_settings() {
        let config = FormatterConfig::from_value(&json!({
            "settings": { "enabled": false, "frontmatterExcludeKeys": ["slug"] }
        }))
        .unwrap()
        .unwrap();
        assert!(!config.enabled);
        assert_eq!(config.frontmatter_exclude_keys, vec!["slug"]);
        assert_eq!(config.target_languages, vec!["latex"]);
    }

    #[test]
    fn rejects_malformed_values() {
        assert!(FormatterConfig::from_value(&json!({ "enabled": "yes" })).is_err());
        assert!(
            FormatterConfig::from_value(&json!({
                "settings": { "targetLanguages": ["markdown"], "frontmatterExcludeKeys": "slug" }
            }))
            .is_err()
        );
    }

    #[test]
    fn finds_unknown_keys() {
        // A misspelled key next to the defaults that the extension adds.
        let value = json!({
            "settings": {
                "enabled": true,
                "targetLanguage": ["markdown"],
                "targetLanguages": ["latex"],
                "formatonSave": false
            }
        });
        assert_eq!(
            FormatterConfig::from_value(&value)
                .unwrap()
                .unwrap()
                .target_languages,
            vec!["latex"]
        );
        assert_eq!(
            FormatterConfig::unknown_keys(&value),
            vec!["formatonSave", "targetLanguage"]
        );
        assert!(FormatterConfig::unknown_keys(&json!({ "enabled": true })).is_empty());
        assert!(FormatterConfig::unknown_keys(&json!(null)).is_empty());
    }

    #[test]
    fn rejects_values_without_known_keys() {
        assert!(FormatterConfig::from_value(&json!(null)).unwrap().is_none());
        assert!(FormatterConfig::from_value(&json!({})).unwrap().is_none());
        assert!(
            FormatterConfig::from_value(&json!({ "settings": {} }))
                .unwrap()
                .is_none()
        );
        assert!(
            FormatterConfig::from_value(&json!({
                "tex-japanese-formatter": { "targetLanguages": ["mdx"] }
            }))
            .unwrap()
            .is_none()
        );
    }
}
