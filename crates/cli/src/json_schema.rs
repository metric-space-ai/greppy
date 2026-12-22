//! JSON Schema, as far as a delivery needs it.
//!
//! A keyword this does not know is refused when the contract is read, never
//! skipped: a check that silently checks less is worse than none.

use regex::Regex;
use serde_json::{Map, Value};

/// Keywords that say something about a schema, not about the data.
const NOTES: &[&str] = &[
    "$schema",
    "$id",
    "$comment",
    "$defs",
    "definitions",
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    // An annotation unless a validator is told otherwise (draft 2020-12).
    "format",
];

const MAX_ERRORS: usize = 10;
const MAX_DEPTH: usize = 128;

#[derive(Debug, Clone)]
pub struct Schema {
    root: Value,
}

impl Schema {
    pub fn new(root: Value) -> Result<Self, String> {
        let schema = Self { root };
        schema.supported(&schema.root, "#")?;
        Ok(schema)
    }

    /// Every violation, at most ten, each with the place it is at.
    pub fn errors(&self, data: &Value) -> Vec<String> {
        let mut errors = Vec::new();
        self.check(&self.root, data, "$", 0, &mut errors);
        errors.truncate(MAX_ERRORS);
        errors
    }

    fn supported(&self, schema: &Value, at: &str) -> Result<(), String> {
        let rules = match schema {
            Value::Bool(_) => return Ok(()),
            Value::Object(rules) => rules,
            _ => return Err(format!("{at} is neither an object nor true or false")),
        };
        for (keyword, value) in rules {
            let here = format!("{at}/{keyword}");
            let wrong = |expected: &str| Err(format!("{here} must be {expected}"));
            match keyword.as_str() {
                "$defs" | "definitions" | "properties" | "patternProperties"
                | "dependentSchemas" => {
                    let Some(members) = value.as_object() else {
                        return wrong("an object");
                    };
                    for (name, member) in members {
                        if keyword == "patternProperties" {
                            Regex::new(name).map_err(|error| format!("{here}: {error}"))?;
                        }
                        self.supported(member, &format!("{here}/{name}"))?;
                    }
                }
                "items"
                | "additionalProperties"
                | "propertyNames"
                | "contains"
                | "not"
                | "if"
                | "then"
                | "else" => self.supported(value, &here)?,
                "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                    let Some(members) = value.as_array() else {
                        return wrong("an array");
                    };
                    for (index, member) in members.iter().enumerate() {
                        self.supported(member, &format!("{here}/{index}"))?;
                    }
                }
                "$ref" => {
                    if value.as_str().and_then(|name| self.target(name)).is_none() {
                        return Err(format!("{here}: {value} is not in this schema"));
                    }
                }
                "type" => {
                    let known = |name: &Value| {
                        matches!(
                            name.as_str(),
                            Some(
                                "null"
                                    | "boolean"
                                    | "object"
                                    | "array"
                                    | "number"
                                    | "string"
                                    | "integer"
                            )
                        )
                    };
                    if !value
                        .as_array()
                        .map_or_else(|| known(value), |names| names.iter().all(known))
                    {
                        return wrong("a JSON type");
                    }
                }
                "pattern" => {
                    let Some(pattern) = value.as_str() else {
                        return wrong("a string");
                    };
                    Regex::new(pattern).map_err(|error| format!("{here}: {error}"))?;
                }
                "enum" => {
                    if !value.is_array() {
                        return wrong("an array");
                    }
                }
                "required" => {
                    if !value
                        .as_array()
                        .is_some_and(|names| names.iter().all(Value::is_string))
                    {
                        return wrong("an array of strings");
                    }
                }
                "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" => {
                    if !value.as_f64().is_some_and(|number| {
                        number.is_finite() && (keyword != "multipleOf" || number > 0.0)
                    }) {
                        return wrong("a number");
                    }
                }
                "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
                | "maxProperties" | "minContains" | "maxContains" => {
                    if !value.is_u64() {
                        return wrong("a whole number");
                    }
                }
                "uniqueItems" => {
                    if !value.is_boolean() {
                        return wrong("true or false");
                    }
                }
                "const" => {}
                keyword if NOTES.contains(&keyword) => {}
                _ => return Err(format!("{here} is not supported by greppy")),
            }
        }
        Ok(())
    }

    fn target(&self, reference: &str) -> Option<&Value> {
        let pointer = reference.strip_prefix('#')?;
        self.root.pointer(pointer)
    }

    fn valid(&self, schema: &Value, data: &Value, depth: usize) -> bool {
        let mut errors = Vec::new();
        self.check(schema, data, "", depth, &mut errors);
        errors.is_empty()
    }

    fn check(
        &self,
        schema: &Value,
        data: &Value,
        at: &str,
        depth: usize,
        errors: &mut Vec<String>,
    ) {
        if errors.len() >= MAX_ERRORS {
            return;
        }
        if depth > MAX_DEPTH {
            errors.push(format!("{at}: nested too deeply"));
            return;
        }
        let rules = match schema {
            Value::Object(rules) => rules,
            Value::Bool(false) => {
                errors.push(format!("{at}: not allowed"));
                return;
            }
            _ => return,
        };
        let depth = depth + 1;
        if let Some(target) = rules
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|name| self.target(name))
        {
            self.check(target, data, at, depth, errors);
        }
        if let Some(expected) = rules.get("type") {
            let fits = expected.as_array().map_or_else(
                || is_type(expected, data),
                |names| names.iter().any(|name| is_type(name, data)),
            );
            if !fits {
                errors.push(format!("{at}: is {}, not {expected}", type_of(data)));
                return;
            }
        }
        if let Some(value) = rules.get("const") {
            if !same(value, data) {
                errors.push(format!("{at}: must be {value}"));
            }
        }
        if let Some(values) = rules.get("enum").and_then(Value::as_array) {
            if !values.iter().any(|value| same(value, data)) {
                errors.push(format!("{at}: must be one of {}", rules["enum"]));
            }
        }
        match data {
            Value::Object(members) => self.check_object(rules, members, at, depth, errors),
            Value::Array(items) => self.check_array(rules, items, at, depth, errors),
            Value::String(text) => check_text(rules, text, at, errors),
            Value::Number(number) => check_number(rules, number, at, errors),
            Value::Null | Value::Bool(_) => {}
        }
        let list = |keyword: &str| rules.get(keyword).and_then(Value::as_array);
        for member in list("allOf").into_iter().flatten() {
            self.check(member, data, at, depth, errors);
        }
        if let Some(members) = list("anyOf") {
            if !members.iter().any(|member| self.valid(member, data, depth)) {
                errors.push(format!("{at}: fits none of the allowed forms"));
            }
        }
        if let Some(members) = list("oneOf") {
            let fits = members
                .iter()
                .filter(|member| self.valid(member, data, depth))
                .count();
            if fits != 1 {
                errors.push(format!(
                    "{at}: fits {fits} of the forms, must fit exactly one"
                ));
            }
        }
        if let Some(member) = rules.get("not") {
            if self.valid(member, data, depth) {
                errors.push(format!("{at}: has a form that is not allowed"));
            }
        }
        if let Some(condition) = rules.get("if") {
            let branch = if self.valid(condition, data, depth) {
                "then"
            } else {
                "else"
            };
            if let Some(member) = rules.get(branch) {
                self.check(member, data, at, depth, errors);
            }
        }
    }

    fn check_object(
        &self,
        rules: &Map<String, Value>,
        members: &Map<String, Value>,
        at: &str,
        depth: usize,
        errors: &mut Vec<String>,
    ) {
        check_count(rules, "Properties", members.len(), "members", at, errors);
        for name in rules
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !members.contains_key(name) {
                errors.push(format!("{at}: \"{name}\" is missing"));
            }
        }
        let object = |keyword: &str| rules.get(keyword).and_then(Value::as_object);
        for (name, value) in members {
            let place = format!("{at}.{name}");
            let mut known = false;
            if let Some(member) = object("properties").and_then(|named| named.get(name)) {
                known = true;
                self.check(member, value, &place, depth, errors);
            }
            for (pattern, member) in object("patternProperties").into_iter().flatten() {
                if Regex::new(pattern).is_ok_and(|pattern| pattern.is_match(name)) {
                    known = true;
                    self.check(member, value, &place, depth, errors);
                }
            }
            if let (false, Some(member)) = (known, rules.get("additionalProperties")) {
                self.check(member, value, &place, depth, errors);
            }
            if let Some(member) = rules.get("propertyNames") {
                self.check(member, &Value::String(name.clone()), &place, depth, errors);
            }
            if let Some(member) = object("dependentSchemas").and_then(|named| named.get(name)) {
                self.check(member, &Value::Object(members.clone()), at, depth, errors);
            }
        }
    }

    fn check_array(
        &self,
        rules: &Map<String, Value>,
        items: &[Value],
        at: &str,
        depth: usize,
        errors: &mut Vec<String>,
    ) {
        check_count(rules, "Items", items.len(), "items", at, errors);
        let first = rules
            .get("prefixItems")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        for (index, item) in items.iter().enumerate() {
            if let Some(member) = first.get(index).or_else(|| rules.get("items")) {
                self.check(member, item, &format!("{at}[{index}]"), depth, errors);
            }
        }
        if rules.get("uniqueItems") == Some(&Value::Bool(true)) {
            for (index, item) in items.iter().enumerate() {
                if items[..index].iter().any(|earlier| same(earlier, item)) {
                    errors.push(format!("{at}[{index}]: is there twice"));
                }
            }
        }
        if let Some(member) = rules.get("contains") {
            let found = items
                .iter()
                .filter(|item| self.valid(member, item, depth))
                .count() as u64;
            let least = rules
                .get("minContains")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let most = rules
                .get("maxContains")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            if found < least || found > most {
                errors.push(format!("{at}: {found} items have the required form"));
            }
        }
    }
}

fn check_count(
    rules: &Map<String, Value>,
    what: &str,
    count: usize,
    unit: &str,
    at: &str,
    errors: &mut Vec<String>,
) {
    let limit = |side: &str| rules.get(&format!("{side}{what}")).and_then(Value::as_u64);
    let count = count as u64;
    if let Some(least) = limit("min").filter(|least| count < *least) {
        errors.push(format!("{at}: has {count} {unit}, needs at least {least}"));
    }
    if let Some(most) = limit("max").filter(|most| count > *most) {
        errors.push(format!("{at}: has {count} {unit}, may have at most {most}"));
    }
}

fn check_text(rules: &Map<String, Value>, text: &str, at: &str, errors: &mut Vec<String>) {
    check_count(
        rules,
        "Length",
        text.chars().count(),
        "characters",
        at,
        errors,
    );
    if let Some(pattern) = rules.get("pattern").and_then(Value::as_str) {
        if !Regex::new(pattern).is_ok_and(|pattern| pattern.is_match(text)) {
            errors.push(format!("{at}: does not match {pattern}"));
        }
    }
}

fn check_number(
    rules: &Map<String, Value>,
    number: &serde_json::Number,
    at: &str,
    errors: &mut Vec<String>,
) {
    let Some(value) = number.as_f64() else {
        return;
    };
    for (keyword, holds, words) in [
        (
            "minimum",
            (|a, b| a >= b) as fn(f64, f64) -> bool,
            "at least",
        ),
        ("maximum", |a, b| a <= b, "at most"),
        ("exclusiveMinimum", |a, b| a > b, "more than"),
        ("exclusiveMaximum", |a, b| a < b, "less than"),
        (
            "multipleOf",
            |a, b| ((a / b) - (a / b).round()).abs() < 1e-9,
            "a multiple of",
        ),
    ] {
        if let Some(limit) = rules.get(keyword).and_then(Value::as_f64) {
            if !holds(value, limit) {
                errors.push(format!(
                    "{at}: is {number}, must be {words} {}",
                    rules[keyword]
                ));
            }
        }
    }
}

fn type_of(data: &Value) -> &'static str {
    match data {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn is_type(expected: &Value, data: &Value) -> bool {
    match expected.as_str() {
        // 1.0 is an integer in JSON Schema.
        Some("integer") => data
            .as_f64()
            .is_some_and(|number| number.fract() == 0.0 && data.is_number()),
        Some(name) => name == type_of(data),
        None => false,
    }
}

/// Equality of JSON Schema: 1 and 1.0 are the same number.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x == y || x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(name, x)| y.get(name).is_some_and(|y| same(x, y)))
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn errors(schema: Value, data: Value) -> Vec<String> {
        Schema::new(schema).unwrap().errors(&data)
    }

    #[test]
    fn a_research_result_is_checked_in_depth() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["company", "sources"],
            "additionalProperties": false,
            "properties": {
                "company": {"type": "string", "minLength": 2},
                "founded": {"type": ["integer", "null"], "minimum": 1800, "maximum": 2100},
                "sources": {
                    "type": "array", "minItems": 1, "uniqueItems": true,
                    "items": {"$ref": "#/$defs/source"}
                }
            },
            "$defs": {"source": {
                "type": "object",
                "required": ["url"],
                "properties": {"url": {"type": "string", "pattern": "^https?://"}}
            }}
        });
        let good = json!({"company": "Festo", "founded": 1925,
            "sources": [{"url": "https://www.festo.com"}]});
        assert!(errors(schema.clone(), good).is_empty());
        assert_eq!(
            errors(
                schema,
                json!({"founded": "1925", "extra": 1, "sources": [{"url": "festo"}, {}]})
            ),
            [
                "$: \"company\" is missing",
                "$.extra: not allowed",
                "$.founded: is string, not [\"integer\",\"null\"]",
                "$.sources[0].url: does not match ^https?://",
                "$.sources[1]: \"url\" is missing",
            ]
        );
    }

    #[test]
    fn every_supported_keyword_accepts_and_refuses() {
        for (schema, good, bad) in [
            (json!({"const": 1}), json!(1.0), json!(2)),
            (json!({"enum": ["a", null]}), json!(null), json!("b")),
            (json!({"type": "integer"}), json!(3.0), json!(3.5)),
            (json!({"type": "boolean"}), json!(true), json!("true")),
            (json!({"exclusiveMinimum": 0}), json!(0.1), json!(0)),
            (json!({"exclusiveMaximum": 1}), json!(0.9), json!(1)),
            (json!({"multipleOf": 0.1}), json!(0.3), json!(0.35)),
            (json!({"maxLength": 2}), json!("äö"), json!("abc")),
            (json!({"maxItems": 1}), json!([1]), json!([1, 2])),
            (json!({"minProperties": 1}), json!({"a": 1}), json!({})),
            (json!({"uniqueItems": true}), json!([1, 2]), json!([1, 1.0])),
            (
                json!({"contains": {"type": "string"}, "maxContains": 1}),
                json!([1, "a"]),
                json!(["a", "b"]),
            ),
            (
                json!({"prefixItems": [{"type": "string"}], "items": {"type": "number"}}),
                json!(["a", 1]),
                json!(["a", "b"]),
            ),
            (
                json!({"patternProperties": {"^x-": {"type": "number"}}, "additionalProperties": false}),
                json!({"x-a": 1}),
                json!({"y": 1}),
            ),
            (
                json!({"propertyNames": {"pattern": "^[a-z]+$"}}),
                json!({"ab": 1}),
                json!({"A": 1}),
            ),
            (
                json!({"allOf": [{"minimum": 1}, {"maximum": 2}]}),
                json!(1),
                json!(3),
            ),
            (
                json!({"anyOf": [{"type": "string"}, {"minimum": 5}]}),
                json!(7),
                json!(2),
            ),
            (
                json!({"oneOf": [{"minimum": 1}, {"minimum": 5}]}),
                json!(3),
                json!(7),
            ),
            (json!({"not": {"type": "null"}}), json!(1), json!(null)),
            (
                json!({"if": {"required": ["a"]}, "then": {"required": ["b"]}}),
                json!({"c": 1}),
                json!({"a": 1}),
            ),
            (
                json!({"dependentSchemas": {"a": {"required": ["b"]}}}),
                json!({"b": 1}),
                json!({"a": 1}),
            ),
        ] {
            assert!(errors(schema.clone(), good).is_empty(), "{schema}");
            assert!(!errors(schema.clone(), bad).is_empty(), "{schema}");
        }
    }

    #[test]
    fn what_is_not_checked_is_refused() {
        for (schema, reason) in [
            (json!({"unevaluatedProperties": false}), "not supported"),
            (json!({"propertis": {}}), "not supported"),
            (
                json!({"$ref": "https://example.org/s.json"}),
                "not in this schema",
            ),
            (json!({"type": "text"}), "a JSON type"),
            (
                json!({"properties": {"a": {"pattern": "("}}}),
                "#/properties/a/pattern",
            ),
            (json!([]), "neither an object"),
        ] {
            let error = Schema::new(schema).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        // A schema that refers to itself without end stops.
        let endless = Schema::new(json!({"$ref": "#"})).unwrap();
        assert!(!endless.errors(&json!(1)).is_empty());
    }
}
