//! Small JSON Schema builders used by the MCP tool registry.
//!
//! Schemas are plain `serde_json::Value` objects so the registry has no
//! proc-macro or reflection dependency and the wire format stays inspectable.

use serde_json::{Value, json};

pub fn obj(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
    })
}

pub fn string(desc: &str) -> Value {
    json!({"type": "string", "description": desc})
}

pub fn nullable_string(desc: &str) -> Value {
    json!({"type": ["string", "null"], "description": desc})
}

pub fn boolean(desc: &str, default: bool) -> Value {
    json!({"type": "boolean", "description": desc, "default": default})
}

pub fn integer(desc: &str, minimum: i64, maximum: i64, default: Option<i64>) -> Value {
    let mut v =
        json!({"type": "integer", "description": desc, "minimum": minimum, "maximum": maximum});
    if let Some(d) = default {
        v["default"] = json!(d);
    }
    v
}

pub fn number(desc: &str, minimum: Option<f64>, maximum: Option<f64>) -> Value {
    let mut v = json!({"type": "number", "description": desc});
    if let Some(m) = minimum {
        v["minimum"] = json!(m);
    }
    if let Some(m) = maximum {
        v["maximum"] = json!(m);
    }
    v
}

pub fn enumeration(desc: &str, values: &[&str], default: Option<&str>) -> Value {
    let mut v = json!({"type": "string", "description": desc, "enum": values});
    if let Some(d) = default {
        v["default"] = json!(d);
    }
    v
}

pub fn array(desc: &str, items: Value) -> Value {
    json!({"type": "array", "description": desc, "items": items})
}

pub fn string_array(desc: &str) -> Value {
    json!({"type": "array", "description": desc, "items": {"type": "string"}, "default": []})
}

pub fn instance_id() -> Value {
    string("Instance identifier returned by create_instance / list_instances.")
}

pub fn screen_xy() -> Value {
    json!({
        "x": number("Horizontal coordinate in physical pixels from the left edge", Some(0.0), None),
        "y": number("Vertical coordinate in physical pixels from the top edge", Some(0.0), None),
    })
}
