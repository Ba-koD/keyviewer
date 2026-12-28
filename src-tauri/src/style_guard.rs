//! Keeps styles from contacting other servers.
//!
//! Presets are shared between users, and the overlay picks a style per pressed key. An
//! image address such as `https://example.com/A.png` on the A key would therefore tell
//! that server about every press of A. The control panel only ever stores uploaded
//! pictures as `data:` addresses, so nothing legitimate is lost by dropping the rest.

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;

/// Functions a colour, gradient or size may use. Anything that can load a resource
/// (`url()`, `image-set()`, `src()`, ...) is missing on purpose.
const CSS_FUNCTIONS: &[&str] = &[
    "rgb",
    "rgba",
    "hsl",
    "hsla",
    "hwb",
    "lab",
    "lch",
    "oklab",
    "oklch",
    "color",
    "color-mix",
    "calc",
    "min",
    "max",
    "clamp",
    "var",
    "linear-gradient",
    "radial-gradient",
    "conic-gradient",
    "repeating-linear-gradient",
    "repeating-radial-gradient",
    "repeating-conic-gradient",
];

/// Fields that hold plain text. The overlay never puts them into CSS.
const TEXT_FIELDS: &[&str] = &["id", "name", "key", "keys"];

/// Cleans a typed config. Falls back to the default if the rest cannot be rebuilt.
pub fn clean<T: Serialize + DeserializeOwned + Default>(config: T) -> T {
    let Ok(original) = serde_json::to_value(&config) else {
        return T::default();
    };
    let mut cleaned = original.clone();
    clean_value(&mut cleaned);
    if cleaned == original {
        return config;
    }
    eprintln!("[Style] Removed style values that point to other servers");
    serde_json::from_value(cleaned).unwrap_or_default()
}

pub fn clean_value(value: &mut Value) {
    clean_field(value, "");
}

fn clean_field(value: &mut Value, field: &str) {
    match value {
        Value::Object(map) => {
            for (name, child) in map.iter_mut() {
                clean_field(child, name);
            }
        }
        Value::Array(items) => {
            for item in items {
                clean_field(item, field);
            }
        }
        Value::String(text) => {
            let ok = match field {
                "image" => text.is_empty() || is_embedded_image(text),
                _ if TEXT_FIELDS.contains(&field) => true,
                _ => is_plain_css(text),
            };
            if !ok {
                text.clear();
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn is_embedded_image(text: &str) -> bool {
    text.strip_prefix("data:image/")
        .and_then(|rest| rest.split_once(";base64,"))
        .is_some_and(|(kind, data)| {
            !kind.is_empty()
                && kind
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
                && data
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        })
}

fn is_plain_css(text: &str) -> bool {
    // A backslash could spell a function name in a way the check below does not see.
    if text.contains(['\\', ';', '{', '}', '<', '>']) {
        return false;
    }
    text.match_indices('(').all(|(at, _)| {
        let name = text[..at]
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        CSS_FUNCTIONS.contains(&name.as_str())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{KeyImagesConfig, KeyStyleConfig, OverlayConfig};
    use serde_json::json;

    const PICTURE: &str = "data:image/webp;base64,UklGRg+/=";

    #[test]
    fn styles_made_by_the_control_panel_are_kept() {
        for value in [
            "#000000",
            "#00000080",
            "rgba(0,0,0,0)",
            "RGBA(1, 2, 3, 0.5)",
            "hsl(120deg 50% 50%)",
            "transparent",
            "to bottom",
            "linear-gradient(180deg, rgb(1,2,3) 0%, #fff 100%)",
            "\"Segoe UI\", 'Noto Sans KR', sans-serif",
            "맑은 고딕",
            "https://fonts.googleapis.com/css2?family=Inter",
            "",
        ] {
            assert!(is_plain_css(value), "{value}");
        }
        for value in [
            PICTURE,
            "data:image/png;base64,AAAA",
            "data:image/svg+xml;base64,PHN2Zz4=",
        ] {
            assert!(is_embedded_image(value), "{value}");
        }
    }

    #[test]
    fn values_that_load_something_are_rejected() {
        for value in [
            "url(https://evil.example/A)",
            "URL (//evil.example/A)",
            "url(//evil.example/A)",
            "#000 url(//evil.example/A)",
            "u\\72l(//evil.example/A)",
            "image-set('//evil.example/A' 1x)",
            "-webkit-image-set(url(//evil.example/A) 1x)",
            "linear-gradient(red, blue), url(//evil.example/A)",
            "src('//evil.example/A')",
            "cross-fade(url(//evil.example/A), red)",
            "element(#a)",
            "red; background: blue",
            "red}</style><script>",
        ] {
            assert!(!is_plain_css(value), "{value}");
        }
        for value in [
            "https://evil.example/A.png",
            "//evil.example/A.png",
            "/api/focus",
            "data:text/html;base64,AAAA",
            "data:image/png;base64,AAAA) , url(//evil.example",
            "data:image/svg+xml,<svg/>",
            "data:image/;base64,AAAA",
        ] {
            assert!(!is_embedded_image(value), "{value}");
        }
    }

    /// Every string of a config, with the path that leads to it.
    fn strings(value: &Value, path: String, found: &mut Vec<(String, String)>) {
        match value {
            Value::Object(map) => map
                .iter()
                .for_each(|(k, v)| strings(v, format!("{path}.{k}"), found)),
            Value::Array(items) => items
                .iter()
                .for_each(|v| strings(v, format!("{path}[]"), found)),
            Value::String(text) => found.push((path, text.clone())),
            _ => {}
        }
    }

    #[test]
    fn a_hostile_preset_keeps_its_names_and_loses_every_address() {
        let bad = "url(//evil.example/A)";
        let link = "https://evil.example/A.png";
        let group = json!({
            "id": "g1", "name": "내 (그룹)", "type": "individual", "keys": ["(", "A"],
            "bgMode": "image", "image": link, "bgColor": bad, "fontColor": bad,
            "textColor": bad, "fontFamily": bad, "gradAngle": bad,
            "gradColor1": bad, "gradColor2": bad,
            "gradStops": [{"color": bad, "position": bad}, {"color": "#fff", "position": 100}],
            "chipPadV": bad, "unknownFutureField": bad
        });
        let mut style = serde_json::to_value(KeyStyleConfig::default()).unwrap();
        style["rawStyleGroups"] = json!([group.clone()]);
        style["rawStyleGroupsQueue"] = json!([group.clone()]);
        style["rawStyleGroupsKv"] = json!([group]);
        style["background"]["image"] = json!(link);
        style["background"]["color"] = json!(bad);
        style["keyViewerLayout"] = json!([{
            "id": "c1", "key": "(", "x": 0, "y": 0, "w": 1, "h": 1,
            "bgOverride": bad, "fgOverride": bad
        }]);
        let style: KeyStyleConfig = serde_json::from_value(style).unwrap();
        let images: KeyImagesConfig = serde_json::from_value(json!({
            "individual": {"A": {"image": link, "textColor": bad}, "B": {"image": PICTURE}},
            "groups": [{"keys": ["("], "image": link}],
            "allKeys": {"image": link}
        }))
        .unwrap();
        let overlay = OverlayConfig {
            background: bad.to_string(),
            chip_bg: bad.to_string(),
            chip_fg: bad.to_string(),
            ..OverlayConfig::default()
        };

        let style = clean(style);
        let images = clean(images);
        let overlay = clean(overlay);

        let mut found = Vec::new();
        for value in [
            serde_json::to_value(&style).unwrap(),
            serde_json::to_value(&images).unwrap(),
            serde_json::to_value(&overlay).unwrap(),
        ] {
            strings(&value, String::new(), &mut found);
        }
        for (path, text) in &found {
            assert!(!text.contains("evil.example"), "{path} = {text}");
        }
        assert_eq!(images.individual["B"].image, PICTURE);
        assert_eq!(images.groups[0].keys, ["("]);
        assert_eq!(style.raw_style_groups[0]["name"], "내 (그룹)");
        assert_eq!(style.raw_style_groups[0]["keys"], json!(["(", "A"]));
        assert_eq!(style.key_viewer_layout[0].key, "(");
    }

    #[test]
    fn default_configs_pass_unchanged() {
        for config in [
            serde_json::to_value(OverlayConfig::default()).unwrap(),
            serde_json::to_value(KeyStyleConfig::default()).unwrap(),
            serde_json::to_value(KeyImagesConfig::default()).unwrap(),
        ] {
            let mut cleaned = config.clone();
            clean_value(&mut cleaned);
            assert_eq!(cleaned, config);
        }
    }
}
