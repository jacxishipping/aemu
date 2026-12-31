use aemu_core::{UiHierarchy, UiNode};

/// Flatten a hierarchy depth-first (pre-order) for searching.
pub fn flatten_nodes(roots: &[UiNode]) -> Vec<&UiNode> {
    fn visit<'a>(node: &'a UiNode, out: &mut Vec<&'a UiNode>) {
        out.push(node);
        for child in &node.children {
            visit(child, out);
        }
    }
    let mut out = Vec::new();
    for root in roots {
        visit(root, &mut out);
    }
    out
}

/// Find the first node matching an optional text substring or regex pattern.
pub fn find_node_by_pattern<'a>(
    hierarchy: &'a UiHierarchy,
    pattern: &str,
    regex: bool,
) -> Option<&'a UiNode> {
    let compiled = if regex {
        Some(regex::Regex::new(pattern).ok()?)
    } else {
        None
    };
    let matches = |value: &str| -> bool {
        if let Some(re) = &compiled {
            re.is_match(value)
        } else {
            value.contains(pattern)
        }
    };
    let nodes = flatten_nodes(&hierarchy.nodes);
    nodes.into_iter().find(|node| {
        node.text.as_deref().is_some_and(matches)
            || node.content_desc.as_deref().is_some_and(matches)
    })
}

/// Find the first node satisfying any provided field filters; fields that are
/// `None` are wildcards. String fields match by substring.
pub fn find_node_by_fields(
    hierarchy: &UiHierarchy,
    text: Option<&str>,
    resource_id: Option<&str>,
    content_desc: Option<&str>,
    class: Option<&str>,
) -> Option<UiNode> {
    let nodes = flatten_nodes(&hierarchy.nodes);
    for node in nodes {
        let text_ok = text.is_none_or(|needle| {
            node.text
                .as_deref()
                .is_some_and(|value| value.contains(needle))
        });
        let id_ok = resource_id.is_none_or(|needle| {
            node.resource_id.as_deref() == Some(needle)
                || node
                    .resource_id
                    .as_deref()
                    .is_some_and(|v| v.contains(needle))
        });
        let desc_ok = content_desc.is_none_or(|needle| {
            node.content_desc
                .as_deref()
                .is_some_and(|value| value.contains(needle))
        });
        let class_ok = class.is_none_or(|needle| {
            node.class
                .as_deref()
                .is_some_and(|value| value.contains(needle) || value == needle)
        });
        if text_ok && id_ok && desc_ok && class_ok {
            return Some(node.clone());
        }
    }
    None
}

/// Return the chain of bounds rects from the root down to the matched node,
/// used as an ancestor path in [`aemu_core::WaitResult`] details.
pub fn describe_path(hierarchy: &UiHierarchy, target: &UiNode) -> Vec<UiNode> {
    fn find_path(node: &UiNode, target: &UiNode, path: &mut Vec<UiNode>) -> bool {
        path.push(node.clone());
        if node == target {
            return true;
        }
        for child in &node.children {
            if find_path(child, target, path) {
                return true;
            }
        }
        path.pop();
        false
    }
    for root in &hierarchy.nodes {
        let mut path = Vec::new();
        if find_path(root, target, &mut path) {
            return path;
        }
    }
    Vec::new()
}

/// Focus/package summary for `dumpsys activity activities` output.
pub fn parse_resumed_activity(dumpsys: &str) -> Option<(String, String)> {
    // Typical lines:
    //   mResumedActivity: ActivityRecord{... u0 com.pkg/.MainActivity t12}
    //   topResumedActivity=ActivityRecord{... com.pkg/com.pkg.MainActivity ...}
    for line in dumpsys.lines() {
        if !(line.contains("mResumedActivity") || line.contains("topResumedActivity")) {
            continue;
        }
        if let Some(start) = line.find("u0 ") {
            let rest = &line[start + 3..];
            let token = rest.split_whitespace().next().unwrap_or("");
            if let Some((pkg, act)) = token.split_once('/') {
                if !pkg.is_empty() && pkg.contains('.') {
                    return Some((pkg.to_string(), act.to_string()));
                }
            }
        }
        // Newer dumpsys formats: "ResumedActivity: ActivityRecord{... com.pkg/.Act}"
        for token in line.split_whitespace() {
            let token = token.trim_end_matches('}');
            if let Some((pkg, act)) = token.split_once('/') {
                if pkg.contains('.') && !pkg.contains('{') && !act.is_empty() {
                    return Some((pkg.to_string(), act.to_string()));
                }
            }
        }
    }
    None
}

/// Whether a resumed activity token matches the requested package/activity
/// filters. `None` filters are wildcards; activity matches by suffix.
pub fn activity_matches(
    resumed: &(String, String),
    package: Option<&str>,
    activity: Option<&str>,
) -> bool {
    let (resumed_pkg, resumed_act) = resumed;
    let pkg_ok = package.is_none_or(|pkg| resumed_pkg == pkg || resumed_pkg.ends_with(pkg));
    let act_ok = activity.is_none_or(|act| {
        resumed_act == act
            || resumed_act.ends_with(act)
            || act.ends_with(resumed_act.as_str())
            || resumed_act.contains(act)
    });
    pkg_ok && act_ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use aemu_core::{Rect, UiHierarchy};

    fn node(
        text: Option<&str>,
        id: Option<&str>,
        desc: Option<&str>,
        children: Vec<UiNode>,
    ) -> UiNode {
        UiNode {
            text: text.map(str::to_string),
            resource_id: id.map(str::to_string),
            class: Some("android.widget.TextView".to_string()),
            package: Some("com.example".to_string()),
            content_desc: desc.map(str::to_string),
            hint: None,
            clickable: false,
            long_clickable: false,
            enabled: true,
            focusable: false,
            focused: false,
            checkable: false,
            checked: false,
            selected: false,
            scrollable: false,
            visible: true,
            bounds: Rect::default(),
            children,
            extra: Default::default(),
        }
    }

    fn hierarchy() -> UiHierarchy {
        let leaf = node(
            Some("Sign in"),
            Some("com.example:id/btn"),
            Some("button"),
            vec![],
        );
        let mid = node(None, None, None, vec![leaf.clone()]);
        let root = node(None, Some("root"), None, vec![mid]);
        UiHierarchy {
            package: Some("com.example".to_string()),
            activity: None,
            nodes: vec![root],
            captured_at_ms: 0,
            compressed: false,
        }
    }

    #[test]
    fn flatten_and_substring_or_regex_match() {
        let h = hierarchy();
        assert_eq!(flatten_nodes(&h.nodes).len(), 3);
        let found = find_node_by_pattern(&h, "Sign", false).unwrap();
        assert_eq!(found.resource_id.as_deref(), Some("com.example:id/btn"));
        let found = find_node_by_pattern(&h, r"^Sign\s+in$", true).unwrap();
        assert_eq!(found.text.as_deref(), Some("Sign in"));
        assert!(find_node_by_pattern(&h, "Missing", false).is_none());
        assert!(find_node_by_pattern(&h, "[unclosed", true).is_none());
        let by_desc = find_node_by_pattern(&h, "button", false).unwrap();
        assert!(by_desc.content_desc.is_some());
    }

    #[test]
    fn field_filters_wildcard_none_and_substring_match() {
        let h = hierarchy();
        let found =
            find_node_by_fields(&h, Some("Sign"), Some("btn"), None, Some("TextView")).unwrap();
        assert_eq!(found.text.as_deref(), Some("Sign in"));
        assert!(find_node_by_fields(&h, Some("Other"), None, None, None).is_none());
        assert!(find_node_by_fields(&h, None, Some("com.example:id/btn"), None, None).is_some());
        assert!(find_node_by_fields(&h, None, None, Some("button"), None).is_some());
    }

    #[test]
    fn path_describes_ancestors() {
        let h = hierarchy();
        let target = find_node_by_pattern(&h, "Sign", false).unwrap();
        let path = describe_path(&h, target);
        assert_eq!(path.len(), 3);
        assert_eq!(path.first().unwrap().resource_id.as_deref(), Some("root"));
        assert_eq!(path.last().unwrap().text.as_deref(), Some("Sign in"));
    }

    #[test]
    fn parses_resumed_activity_lines() {
        let dumpsys = "\
  mResumedActivity: ActivityRecord{abc123 u0 com.example.app/.MainActivity t42}
";
        let resumed = parse_resumed_activity(dumpsys).unwrap();
        assert_eq!(
            resumed,
            ("com.example.app".to_string(), ".MainActivity".to_string())
        );
        assert!(activity_matches(
            &resumed,
            Some("com.example.app"),
            Some("MainActivity")
        ));
        assert!(!activity_matches(&resumed, Some("com.other"), None));
        let dumpsys2 = "  topResumedActivity=ActivityRecord{c u0 com.other/com.other.ui.Home t1}\n";
        let resumed2 = parse_resumed_activity(dumpsys2).unwrap();
        assert_eq!(resumed2.1, "com.other.ui.Home");
        assert!(activity_matches(&resumed2, None, Some("Home")));
        assert!(parse_resumed_activity("nothing here").is_none());
    }
}
