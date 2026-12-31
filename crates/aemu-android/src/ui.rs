use aemu_core::{AemuError, Rect, Result, UiHierarchy, UiNode};
use std::collections::BTreeMap;

/// Parse `uiautomator dump` XML into a typed [`UiHierarchy`].
///
/// The parser is a small, dependency-free scanner tailored to Android's
/// regular `<hierarchy>/<node>` output: it handles attributes with single or
/// double quotes, XML entities, self-closing nodes and nested node elements.
/// Non-`node` elements inside `<hierarchy>` are ignored rather than failing.
pub fn parse_ui_hierarchy(xml: &str, captured_at_ms: u64, compressed: bool) -> Result<UiHierarchy> {
    if xml.trim().is_empty() {
        return Err(AemuError::InvalidInput(
            "UI hierarchy XML is empty".to_string(),
        ));
    }
    let mut nodes: Vec<UiNode> = Vec::new();
    let mut stack: Vec<UiNode> = Vec::new();
    let mut saw_hierarchy = false;
    let mut package: Option<String> = None;

    let mut i = 0usize;
    while let Some(rel) = xml[i..].find('<') {
        let start = i + rel;
        let Some(end_rel) = xml[start..].find('>') else {
            return Err(AemuError::InvalidInput(
                "unterminated XML tag in UI hierarchy".to_string(),
            ));
        };
        let end = start + end_rel;
        let inner = &xml[start + 1..end];
        i = end + 1;
        let trimmed = inner.trim();
        if trimmed.starts_with('?') || trimmed.starts_with('!') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('/') {
            let name = rest.trim();
            if name == "node" {
                let node = stack.pop().ok_or_else(|| {
                    AemuError::InvalidInput("unbalanced </node> in UI hierarchy".to_string())
                })?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    nodes.push(node);
                }
            }
            continue;
        }
        let self_closing = trimmed.ends_with('/');
        let tag_body = trimmed.trim_end_matches('/').trim();
        let (name, attr_text) = match tag_body.find(char::is_whitespace) {
            Some(pos) => (&tag_body[..pos], tag_body[pos..].trim()),
            None => (tag_body, ""),
        };
        if name == "hierarchy" {
            saw_hierarchy = true;
            // Capture the rotation attribute in no field; ignored.
            let _ = attr_text;
            continue;
        }
        if name != "node" {
            continue;
        }
        let attrs = parse_attributes(attr_text)?;
        let node = node_from_attrs(&attrs);
        if package.is_none() {
            package = node.package.clone();
        }
        if self_closing {
            if let Some(parent) = stack.last_mut() {
                parent.children.push(node);
            } else {
                nodes.push(node);
            }
        } else {
            stack.push(node);
        }
    }
    if !stack.is_empty() {
        return Err(AemuError::InvalidInput(
            "unterminated <node> elements in UI hierarchy".to_string(),
        ));
    }
    if !saw_hierarchy && nodes.is_empty() {
        return Err(AemuError::InvalidInput(
            "UI hierarchy XML contains no <hierarchy> or <node> elements".to_string(),
        ));
    }
    Ok(UiHierarchy {
        package,
        activity: None,
        nodes,
        captured_at_ms,
        compressed,
    })
}

fn parse_attributes(text: &str) -> Result<BTreeMap<String, String>> {
    let mut attrs = BTreeMap::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name = &text[name_start..i];
        if name.is_empty() {
            return Err(AemuError::InvalidInput(
                "malformed attribute in UI hierarchy".to_string(),
            ));
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            // Attribute without a value: treat as empty.
            attrs.insert(name.to_string(), String::new());
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            return Err(AemuError::InvalidInput(format!(
                "attribute '{name}' is missing a quoted value"
            )));
        }
        let quote = bytes[i];
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(AemuError::InvalidInput(format!(
                "attribute '{name}' has an unterminated value"
            )));
        }
        let value = decode_entities(&text[value_start..i]);
        attrs.insert(name.to_string(), value);
        i += 1;
    }
    Ok(attrs)
}

fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        let Some(semi) = rest.find(';') else {
            out.push_str(rest);
            return out;
        };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            other if other.starts_with("#x") || other.starts_with("#X") => {
                u32::from_str_radix(&other[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            other if other.starts_with('#') => {
                other[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn flag(attrs: &BTreeMap<String, String>, key: &str) -> bool {
    matches!(attrs.get(key).map(String::as_str), Some("true") | Some("1"))
}

fn optional(attrs: &BTreeMap<String, String>, key: &str) -> Option<String> {
    attrs.get(key).filter(|v| !v.is_empty()).cloned()
}

fn parse_bounds(raw: &str) -> Rect {
    // Format: [left,top][right,bottom]
    let digits: Vec<i32> = raw
        .split(|c: char| !(c.is_ascii_digit() || c == '-'))
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<i32>().ok())
        .collect();
    if digits.len() >= 4 {
        Rect {
            left: digits[0],
            top: digits[1],
            right: digits[2],
            bottom: digits[3],
        }
    } else {
        Rect::default()
    }
}

fn node_from_attrs(attrs: &BTreeMap<String, String>) -> UiNode {
    const KNOWN: &[&str] = &[
        "text",
        "resource-id",
        "class",
        "package",
        "content-desc",
        "hint",
        "clickable",
        "long-clickable",
        "enabled",
        "focusable",
        "focused",
        "checkable",
        "checked",
        "selected",
        "scrollable",
        "visible",
        "bounds",
    ];
    let mut extra = BTreeMap::new();
    for (key, value) in attrs {
        if !KNOWN.contains(&key.as_str()) {
            extra.insert(key.clone(), serde_json::Value::String(value.clone()));
        }
    }
    UiNode {
        text: optional(attrs, "text"),
        resource_id: optional(attrs, "resource-id"),
        class: optional(attrs, "class"),
        package: optional(attrs, "package"),
        content_desc: optional(attrs, "content-desc"),
        hint: optional(attrs, "hint"),
        clickable: flag(attrs, "clickable"),
        long_clickable: flag(attrs, "long-clickable"),
        enabled: attrs.get("enabled").is_none_or(|v| v == "true" || v == "1"),
        focusable: flag(attrs, "focusable"),
        focused: flag(attrs, "focused"),
        checkable: flag(attrs, "checkable"),
        checked: flag(attrs, "checked"),
        selected: flag(attrs, "selected"),
        scrollable: flag(attrs, "scrollable"),
        visible: attrs.get("visible").is_none_or(|v| v == "true" || v == "1"),
        bounds: parse_bounds(attrs.get("bounds").map(String::as_str).unwrap_or("")),
        children: Vec::new(),
        extra,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation="0"><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.example.app" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,0][1080,2400]"><node index="1" text="Sign &amp; in" resource-id="com.example.app:id/btn" class="android.widget.Button" package="com.example.app" content-desc="Sign in button" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="true" password="false" selected="false" bounds="[100,200][900,320]" /><node index="2" text="Hello &#10;World" resource-id="" class="android.widget.TextView" package="com.example.app" content-desc="" checkable="false" checked="false" clickable="false" enabled="false" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,400][500,500]"><node index="3" text="" resource-id="" class="android.view.View" package="com.example.app" content-desc="child" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[10,10][20,20]" /></node></node><node index="4" text="Second root" resource-id="" class="android.widget.TextView" package="com.other" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,0][1,1]" /></hierarchy>"#;

    #[test]
    fn parses_nested_nodes_attributes_and_entities() {
        let h = parse_ui_hierarchy(SAMPLE, 1234, false).unwrap();
        assert_eq!(h.package.as_deref(), Some("com.example.app"));
        assert_eq!(h.nodes.len(), 2);
        let root = &h.nodes[0];
        assert_eq!(root.children.len(), 2);
        let button = &root.children[0];
        assert_eq!(button.text.as_deref(), Some("Sign & in"));
        assert_eq!(
            button.resource_id.as_deref(),
            Some("com.example.app:id/btn")
        );
        assert!(button.clickable && button.long_clickable && button.focusable);
        assert_eq!(button.content_desc.as_deref(), Some("Sign in button"));
        assert_eq!(
            button.bounds,
            Rect {
                left: 100,
                top: 200,
                right: 900,
                bottom: 320
            }
        );
        assert_eq!(button.extra.get("index").unwrap(), "1");
        let text = &root.children[1];
        assert_eq!(text.text.as_deref(), Some("Hello \nWorld"));
        assert!(!text.enabled);
        assert_eq!(text.children.len(), 1);
        assert_eq!(text.children[0].content_desc.as_deref(), Some("child"));
        let found = h.find_by_resource_id("com.example.app:id/btn").unwrap();
        assert_eq!(found.bounds.width(), 800);
        assert!(h.find_by_text_contains("Second").is_some());
        assert_eq!(h.captured_at_ms, 1234);
    }

    #[test]
    fn rejects_malformed_or_empty_xml() {
        assert!(parse_ui_hierarchy("", 0, false).is_err());
        assert!(
            parse_ui_hierarchy(
                "<hierarchy><node text=\"unterminated></hierarchy>",
                0,
                false
            )
            .is_err()
        );
        assert!(parse_ui_hierarchy("<hierarchy><node></hierarchy>", 0, false).is_err());
        assert!(parse_ui_hierarchy("no tags here", 0, false).is_err());
        let empty_h =
            parse_ui_hierarchy("<hierarchy rotation=\"0\"></hierarchy>", 0, true).unwrap();
        assert!(empty_h.nodes.is_empty());
        assert!(empty_h.compressed);
    }

    #[test]
    fn attribute_parser_accepts_single_quotes_and_valueless_attrs() {
        let attrs = parse_attributes("a='x' b=\"y\" c").unwrap();
        assert_eq!(attrs.get("a").unwrap(), "x");
        assert_eq!(attrs.get("b").unwrap(), "y");
        assert_eq!(attrs.get("c").unwrap(), "");
        let attrs = parse_attributes("bad=unquoted").unwrap_err();
        assert!(attrs.to_string().contains("quoted"));
    }

    #[test]
    fn unknown_attributes_are_preserved_in_extra() {
        let xml = r#"<hierarchy><node text="t" bounds="[0,0][10,10]" password="true" custom="v" /></hierarchy>"#;
        let h = parse_ui_hierarchy(xml, 0, false).unwrap();
        let node = &h.nodes[0];
        assert_eq!(node.extra.get("password").unwrap(), "true");
        assert_eq!(node.extra.get("custom").unwrap(), "v");
        assert_eq!(
            node.bounds,
            Rect {
                left: 0,
                top: 0,
                right: 10,
                bottom: 10
            }
        );
    }
}
