//! Schema 遍历原语：三种遍历器（可变/计数/只读带路径）共享的子 schema 关键字清单与骨架。

use std::fmt::Write as _;

use astrcode_core::llm::LlmError;
use serde_json::{Map, Value};

/// 三种遍历器共享的子 schema 关键字清单：数组形态与对象形态各一组。
const CHILD_SCHEMA_KEYWORDS: [&str; 4] = ["anyOf", "oneOf", "allOf", "prefixItems"];
const DEFINITION_KEYWORDS: [&str; 3] = ["$defs", "definitions", "patternProperties"];

#[derive(Clone, Copy)]
pub(super) enum PathPart<'a> {
    Key(&'a str),
    Index(usize),
}

/// 懒格式化的 schema 路径栈：仅在校验报错冷路径上拼接 JSON Pointer，正常路径零字符串分配。
pub(super) struct SchemaPath<'a> {
    root: &'a str,
    parts: Vec<PathPart<'a>>,
}

impl<'a> SchemaPath<'a> {
    pub(super) fn new(root: &'a str) -> Self {
        Self {
            root,
            parts: Vec::new(),
        }
    }

    pub(super) fn format_with(&self, extra: &[PathPart<'_>]) -> String {
        if self.parts.is_empty() && extra.is_empty() {
            return self.root.to_owned();
        }
        let mut out = String::from(self.root.trim_end_matches('/'));
        for part in self.parts.iter().chain(extra.iter()) {
            out.push('/');
            match *part {
                PathPart::Key(segment) => {
                    for ch in segment.chars() {
                        match ch {
                            '~' => out.push_str("~0"),
                            '/' => out.push_str("~1"),
                            other => out.push(other),
                        }
                    }
                },
                PathPart::Index(index) => {
                    let _ = write!(&mut out, "{index}");
                },
            }
        }
        out
    }

    fn push(&mut self, part: PathPart<'a>) {
        self.parts.push(part);
    }

    fn pop(&mut self) {
        self.parts.pop();
    }
}

/// 遍历所有子 schema；回调返回 `false` 时提前停止。三种遍历器共享的骨架。
fn for_each_child_schema_mut(
    schema: &mut Map<String, Value>,
    mut visit: impl FnMut(&mut Value) -> bool,
) -> bool {
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        for child in properties.values_mut() {
            if !visit(child) {
                return false;
            }
        }
    }
    if let Some(items) = schema.get_mut("items")
        && !visit(items)
    {
        return false;
    }
    for keyword in CHILD_SCHEMA_KEYWORDS {
        if let Some(Value::Array(children)) = schema.get_mut(keyword) {
            for child in children {
                if !visit(child) {
                    return false;
                }
            }
        }
    }
    for keyword in DEFINITION_KEYWORDS {
        if let Some(Value::Object(definitions)) = schema.get_mut(keyword) {
            for child in definitions.values_mut() {
                if !visit(child) {
                    return false;
                }
            }
        }
    }
    true
}

pub(super) fn visit_child_schemas_mut_count(
    schema: &mut Map<String, Value>,
    maximum: usize,
    mut visit: impl FnMut(&mut Value, usize) -> usize,
) -> usize {
    let mut visited = 0;
    for_each_child_schema_mut(schema, |child| {
        if visited == maximum {
            return false;
        }
        visited += visit(child, maximum - visited);
        visited < maximum
    });
    visited
}

pub(super) fn visit_child_schemas_mut(schema: &mut Value, mut visit: impl FnMut(&mut Value)) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    for_each_child_schema_mut(object, |child| {
        visit(child);
        true
    });
}

pub(super) fn visit_child_schemas<'a>(
    schema: &'a Map<String, Value>,
    path: &mut SchemaPath<'a>,
    mut visit: impl FnMut(&'a Value, &mut SchemaPath<'a>) -> Result<(), LlmError>,
) -> Result<(), LlmError> {
    if let Some(Value::Object(properties)) = schema.get("properties") {
        path.push(PathPart::Key("properties"));
        for (name, child) in properties {
            path.push(PathPart::Key(name.as_str()));
            let res = visit(child, path);
            path.pop();
            res?;
        }
        path.pop();
    }
    if let Some(items) = schema.get("items") {
        path.push(PathPart::Key("items"));
        let res = visit(items, path);
        path.pop();
        res?;
    }
    for keyword in CHILD_SCHEMA_KEYWORDS {
        if let Some(Value::Array(children)) = schema.get(keyword) {
            path.push(PathPart::Key(keyword));
            for (index, child) in children.iter().enumerate() {
                path.push(PathPart::Index(index));
                let res = visit(child, path);
                path.pop();
                res?;
            }
            path.pop();
        }
    }
    for keyword in DEFINITION_KEYWORDS {
        if let Some(Value::Object(definitions)) = schema.get(keyword) {
            path.push(PathPart::Key(keyword));
            for (name, child) in definitions {
                path.push(PathPart::Key(name.as_str()));
                let res = visit(child, path);
                path.pop();
                res?;
            }
            path.pop();
        }
    }
    Ok(())
}

pub(super) fn any_child_schema(
    schema: &Map<String, Value>,
    mut predicate: impl FnMut(&Value) -> bool,
) -> bool {
    if let Some(Value::Object(properties)) = schema.get("properties")
        && properties.values().any(&mut predicate)
    {
        return true;
    }
    if let Some(items) = schema.get("items")
        && predicate(items)
    {
        return true;
    }
    for keyword in CHILD_SCHEMA_KEYWORDS {
        if let Some(Value::Array(children)) = schema.get(keyword)
            && children.iter().any(&mut predicate)
        {
            return true;
        }
    }
    for keyword in DEFINITION_KEYWORDS {
        if let Some(Value::Object(definitions)) = schema.get(keyword)
            && definitions.values().any(&mut predicate)
        {
            return true;
        }
    }
    false
}

pub(super) fn is_object_schema_object(object: &Map<String, Value>) -> bool {
    object.contains_key("properties")
        || match object.get("type") {
            Some(Value::String(kind)) => kind == "object",
            Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
            _ => false,
        }
}

pub(super) fn is_union_schema(schema: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    object.contains_key("anyOf")
        || object
            .get("type")
            .and_then(Value::as_array)
            .is_some_and(|types| types.len() > 1)
}
