//! 对照 Rig 0.47.2 的五组上游用例，通过公开接口验证工作站使用的 JSON Schema 语义。
//! 上游提交 681638ff4d5d9dc84b115568947da9396a055a5c。任意精度字面量的私有比较器由上游测试。
// Copyright (c) 2024, Playgrounds Analytics Inc.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

use rig_core::tool::validate::{Problem, validate};
use serde_json::{Value, json};

/// Each problem as `at: what`.
fn problems(schema: &Value, value: &Value) -> Vec<String> {
    validate(schema, value)
        .err()
        .unwrap_or_default()
        .iter()
        .map(Problem::to_string)
        .collect()
}
#[test]
fn an_integer_is_a_whole_number_a_64_bit_integer_holds() {
    let offset =
        json!({"type": "object", "properties": {"offset": {"type": "integer", "minimum": 0}}});
    for whole in [json!(1), json!(1.0), json!(30.0), json!(1e19)] {
        assert_eq!(
            problems(&offset, &json!({"offset": whole})),
            Vec::<String>::new()
        );
    }
    let refused = |offset_value: Value| problems(&offset, &json!({"offset": offset_value}));
    assert_eq!(
        refused(json!(1.5)),
        ["/offset: expected an integer, got a number with a fraction"]
    );
    assert_eq!(refused(json!(-1)), ["/offset: expected at least 0, got -1"]);
    assert_eq!(
        refused(json!(1e30)),
        ["/offset: expected an integer, got a number out of an integer's range"]
    );
    let text = json!({"type": "string"});
    assert_eq!(
        problems(&text, &json!(1e30)),
        ["expected a string, got a number"]
    );
}

#[test]
fn bounds_and_const_compare_large_integers_exactly() {
    let below = json!(9_007_199_254_740_992_u64);
    let above = json!(9_007_199_254_740_993_u64);
    let fits = |schema: Value, value: &Value| validate(&schema, value).is_ok();
    assert!(!fits(json!({"maximum": below}), &above));
    assert!(fits(json!({"exclusiveMinimum": below}), &above));
    assert!(!fits(json!({"minimum": above}), &below));
    assert!(fits(
        json!({"exclusiveMaximum": 18_446_744_073_709_551_616.0}),
        &json!(u64::MAX)
    ));
    assert!(fits(json!({"exclusiveMinimum": -3.5}), &json!(-3)));
    assert!(fits(json!({"maximum": 5.0}), &json!(5)));
    assert!(!fits(json!({"const": 9_007_199_254_740_992.0}), &above));
    assert!(fits(json!({"enum": [5.0]}), &json!(5)));
}

#[test]
fn combinators_and_local_refs_are_checked_and_a_remote_ref_accepts() {
    let either = json!({"anyOf": [{"type": "string"}, {"type": "integer"}]});
    assert_eq!(validate(&either, &json!(3)), Ok(()));
    assert_eq!(
        problems(&either, &json!(true)),
        ["expected a string or an integer, got a boolean"]
    );
    let one = json!({"oneOf": [{"type": "number"}, {"type": "integer"}]});
    assert_eq!(validate(&one, &json!(1.5)), Ok(()));
    assert_eq!(
        problems(&one, &json!(1)),
        ["fits 2 of its `oneOf` alternatives, not exactly one"]
    );

    // A recursive draft 2020-12 tree, as schemars 1.x emits it.
    let tree = json!({
        "$ref": "#/$defs/node",
        "$defs": {"node": {"type": "object", "required": ["name"],
            "properties": {"name": {"type": "string"},
                "children": {"type": "array", "items": {"$ref": "#/$defs/node"}}}}},
    });
    assert_eq!(
        validate(&tree, &json!({"name": "a", "children": [{"name": "b"}]})),
        Ok(())
    );
    assert_eq!(
        problems(&tree, &json!({"name": "a", "children": [{"children": []}]})),
        ["/children/0/name: missing"]
    );

    // A draft-07 schema, as most MCP servers send.
    let mcp = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "properties": {"range": {"$ref": "#/definitions/Range"}},
        "definitions": {"Range": {"type": "object",
            "properties": {"start": {"type": "integer", "minimum": 0}}}},
    });
    assert_eq!(
        problems(&mcp, &json!({"range": {"start": -1}})),
        ["/range/start: expected at least 0, got -1"]
    );

    // A remote, an unresolvable and a self-looping ref accept.
    for schema in [
        json!({"$ref": "https://example.com/schema.json"}),
        json!({"$ref": "#/$defs/missing"}),
        json!({"$ref": "#"}),
    ] {
        assert_eq!(validate(&schema, &json!(42)), Ok(()), "{schema}");
    }
}

#[test]
fn a_length_or_item_limit_written_as_a_whole_float_is_enforced_like_an_integer() {
    for limit in [json!(2), json!(2.0)] {
        let cases = [
            (
                "minLength",
                json!("a"),
                "expected at least 2 characters, got 1",
            ),
            (
                "maxLength",
                json!("abc"),
                "expected at most 2 characters, got 3",
            ),
            ("minItems", json!([1]), "expected at least 2 items, got 1"),
            (
                "maxItems",
                json!([1, 2, 3]),
                "expected at most 2 items, got 3",
            ),
        ];
        for (keyword, value, problem) in cases {
            let schema = json!({ keyword: limit });
            assert_eq!(problems(&schema, &value), [problem], "{schema}");
        }
    }
    // A tool's property, as a model's call reaches it.
    let schema = json!({
        "type": "object",
        "properties": {"code": {"type": "string", "maxLength": 3.0}},
    });
    assert_eq!(
        problems(&schema, &json!({"code": "abcde"})),
        ["/code: expected at most 3 characters, got 5"],
    );
}

#[test]
fn a_length_or_item_limit_that_is_not_a_count_is_ignored() {
    for limit in [json!(2.5), json!(-1.0), json!(-1), json!("2")] {
        for keyword in ["minLength", "maxLength", "minItems", "maxItems"] {
            let schema = json!({ keyword: limit });
            for value in [json!(""), json!("abcdef"), json!([]), json!([1, 2, 3])] {
                assert_eq!(validate(&schema, &value), Ok(()), "{schema} {value}");
            }
        }
    }
}

#[test]
fn sdk_tool_schema_reaches_pi_without_host_annotations() -> Result<(), &'static str> {
    use rig_core::{completion::ToolDefinition, message::ToolName};
    let input = json!({"reads_left":3,"tool_policy":"read","tasks_left":0});
    let tools = super::super::registry::definitions(&input).ok_or("registry unavailable")?;
    let read = tools
        .iter()
        .find(|t| t.name.as_str() == "read")
        .ok_or("read missing")?;
    let wire = serde_json::to_value(read).map_err(|_| "serialization failed")?;
    assert_eq!(wire.as_object().map(|v| v.len()), Some(3));
    assert_eq!(wire["name"], "read");
    assert!(wire["description"].is_string());
    assert_eq!(wire["parameters"], read.parameters);
    let restored: ToolDefinition =
        serde_json::from_value(wire).map_err(|_| "deserialization failed")?;
    assert_eq!(read, &restored);
    assert!(validate(&restored.parameters, &json!({"path":"build.txt"})).is_ok());
    assert!(
        validate(
            &restored.parameters,
            &json!({"path":"build.txt","name":"write"})
        )
        .is_err()
    );
    assert!(ToolName::new("").is_err());
    Ok(())
}
