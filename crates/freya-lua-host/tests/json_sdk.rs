//! `freya.json` SDK conversion, bounds and strict parsing behavior.

mod common;

use freya_lua_host::{
    CallContext, HostValue, LuaHost, LuaHostError, LuaHostErrorCode, RealmHandle, RealmLimits,
    ValueLimits,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

fn eval(realm: &RealmHandle, source: &str) -> Result<HostValue, LuaHostError> {
    block_on(realm.eval(source, "@test/json", CallContext::new()))
}

fn host_with_limits(limits: ValueLimits) -> LuaHost {
    let realm_limits = RealmLimits {
        value_limits: limits,
        ..RealmLimits::default()
    };
    expect_ok(LuaHost::with_limits(test_dispatcher(), realm_limits))
}

fn lua_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 || ch as u32 == 0x7f => {
                out.push_str(&format!("\\{:03}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[test]
fn json_round_trips_bounded_structures_and_unicode() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(eval(
        &realm,
        r#"
        local original = {
            name = "héllo 世界",
            count = 42,
            ratio = 1.5,
            negative = -7,
            ok = true,
            off = false,
            tags = { "alpha", "beta" },
            nested = { inner = "value", numbers = { 1, 2, 3 } },
        }
        local encoded = freya.json.encode(original)
        local decoded = freya.json.decode(encoded)
        return {
            encoded = encoded,
            name = decoded.name,
            count = decoded.count,
            ratio = decoded.ratio,
            negative = decoded.negative,
            ok = decoded.ok,
            off = decoded.off,
            tags = decoded.tags,
            nested = decoded.nested,
        }
        "#,
    ));
    assert_eq!(
        value.get("encoded"),
        Some(&HostValue::String(
            "{\"count\":42,\"name\":\"héllo 世界\",\"negative\":-7,\
             \"nested\":{\"inner\":\"value\",\"numbers\":[1,2,3]},\
             \"off\":false,\"ok\":true,\"ratio\":1.5,\"tags\":[\"alpha\",\"beta\"]}"
                .to_owned()
        ))
    );
    assert_eq!(
        value.get("name"),
        Some(&HostValue::String("héllo 世界".to_owned()))
    );
    assert_eq!(value.get("count"), Some(&HostValue::Integer(42)));
    assert_eq!(value.get("ratio"), Some(&HostValue::Float(1.5)));
    assert_eq!(value.get("negative"), Some(&HostValue::Integer(-7)));
    assert_eq!(value.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("off"), Some(&HostValue::Bool(false)));
    assert_eq!(
        value.get("tags"),
        Some(&HostValue::Array(vec![
            HostValue::String("alpha".to_owned()),
            HostValue::String("beta".to_owned()),
        ]))
    );
    assert_eq!(
        value.get("nested"),
        Some(&HostValue::map([
            ("inner".to_owned(), HostValue::String("value".to_owned())),
            (
                "numbers".to_owned(),
                HostValue::Array(vec![
                    HostValue::Integer(1),
                    HostValue::Integer(2),
                    HostValue::Integer(3),
                ])
            ),
        ]))
    );
    realm.shutdown();
}

#[test]
fn json_encode_is_deterministic_and_handles_scalars() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(eval(
        &realm,
        r#"
        return {
            null_value = freya.json.encode(nil),
            bool_true = freya.json.encode(true),
            bool_false = freya.json.encode(false),
            zero = freya.json.encode(0),
            negative = freya.json.encode(-42),
            max = freya.json.encode(math.maxinteger),
            min = freya.json.encode(math.mininteger),
            float = freya.json.encode(1.5),
            text = freya.json.encode("line\nquote\"slash\\"),
            unicode = freya.json.encode("héllo 世界"),
            array = freya.json.encode({ 1, "two", false }),
            ordered = freya.json.encode({ z = 1, a = 2, m = 3 }),
            ordered_after_decode = freya.json.encode(
                freya.json.decode([[{"z":1,"a":2,"m":3}]])
            ),
            empty_table = freya.json.encode({}),
        }
        "#,
    ));
    let expected = [
        ("null_value", "null".to_owned()),
        ("bool_true", "true".to_owned()),
        ("bool_false", "false".to_owned()),
        ("zero", "0".to_owned()),
        ("negative", "-42".to_owned()),
        ("max", "9223372036854775807".to_owned()),
        ("min", "-9223372036854775808".to_owned()),
        ("float", "1.5".to_owned()),
        ("text", "\"line\\nquote\\\"slash\\\\\"".to_owned()),
        ("unicode", "\"héllo 世界\"".to_owned()),
        ("array", "[1,\"two\",false]".to_owned()),
        ("ordered", "{\"a\":2,\"m\":3,\"z\":1}".to_owned()),
        (
            "ordered_after_decode",
            "{\"a\":2,\"m\":3,\"z\":1}".to_owned(),
        ),
        ("empty_table", "{}".to_owned()),
    ];
    for (key, expected) in expected {
        assert_eq!(
            value.get(key),
            Some(&HostValue::String(expected)),
            "unexpected encoding for `{key}`"
        );
    }
    realm.shutdown();
}

#[test]
fn json_decode_installs_lua_values_and_preserves_integer_precision() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(eval(
        &realm,
        r#"
        local decoded = freya.json.decode([[
        {
          "big": 9007199254740993,
          "large": 9223372036854775808,
          "min": -9223372036854775808,
          "float": 1.25,
          "exp": 1e2,
          "text": "héllo \u4e16\u754c",
          "list": [1, 2, 3],
          "object": {"b": 2, "a": 1},
          "yes": true,
          "no": false,
          "nothing": null
        }
        ]])
        return {
            big = decoded.big,
            big_type = math.type(decoded.big),
            large_is_float = math.type(decoded.large) == "float" and decoded.large > 0,
            min = decoded.min,
            min_type = math.type(decoded.min),
            float = decoded.float,
            exp = decoded.exp,
            text = decoded.text,
            list = decoded.list,
            object = decoded.object,
            yes = decoded.yes,
            no = decoded.no,
            nothing_type = type(decoded.nothing),
            has_nothing = decoded.nothing ~= nil,
        }
        "#,
    ));
    assert_eq!(
        value.get("big"),
        Some(&HostValue::Integer(9_007_199_254_740_993))
    );
    assert_eq!(
        value.get("big_type"),
        Some(&HostValue::String("integer".to_owned()))
    );
    assert_eq!(value.get("large_is_float"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("min"), Some(&HostValue::Integer(i64::MIN)));
    assert_eq!(
        value.get("min_type"),
        Some(&HostValue::String("integer".to_owned()))
    );
    assert_eq!(value.get("float"), Some(&HostValue::Float(1.25)));
    assert_eq!(value.get("exp"), Some(&HostValue::Float(100.0)));
    assert_eq!(
        value.get("text"),
        Some(&HostValue::String("héllo 世界".to_owned()))
    );
    assert_eq!(
        value.get("list"),
        Some(&HostValue::Array(vec![
            HostValue::Integer(1),
            HostValue::Integer(2),
            HostValue::Integer(3),
        ]))
    );
    assert_eq!(
        value.get("object"),
        Some(&HostValue::map([
            ("a".to_owned(), HostValue::Integer(1)),
            ("b".to_owned(), HostValue::Integer(2)),
        ]))
    );
    assert_eq!(value.get("yes"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("no"), Some(&HostValue::Bool(false)));
    assert_eq!(
        value.get("nothing_type"),
        Some(&HostValue::String("nil".to_owned()))
    );
    assert_eq!(value.get("has_nothing"), Some(&HostValue::Bool(false)));
    realm.shutdown();
}

#[test]
fn json_encode_rejects_invalid_lua_values() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let cases = [
        r#"return freya.json.encode(function() end)"#,
        r#"return freya.json.encode(freya.async.stream({}))"#,
        r#"local t = {}; t.loop = t; return freya.json.encode(t)"#,
        r#"return freya.json.encode({ 1, key = "value" })"#,
        r#"local t = {}; t[2] = "b"; return freya.json.encode(t)"#,
        r#"return freya.json.encode(math.huge)"#,
        r#"return freya.json.encode(-math.huge)"#,
        r#"return freya.json.encode(0/0)"#,
        r#"return freya.json.encode(string.char(255))"#,
    ];
    for source in cases {
        let error = expect_err(eval(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "source: {source}"
        );
    }
    let error = expect_err(eval(&realm, r#"return freya.json.decode(42)"#));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);
    let error = expect_err(eval(
        &realm,
        r#"return freya.json.decode(string.char(255))"#,
    ));
    assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);
    realm.shutdown();
}

#[test]
fn json_decode_rejects_malformed_and_duplicate_input() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let malformed = [
        "",
        "   ",
        "[",
        "{",
        "[1,]",
        "{\"a\":1,}",
        "{\"a\":}",
        "{a:1}",
        "'single'",
        "true false",
        "1 2",
        "01",
        "1.",
        "1e",
        "-",
        "NaN",
        "Infinity",
        "1e400",
        "tru",
        "[1,2",
        "{\"a\":1",
        "\"\\x\"",
        "\"\\ud800\"",
        "\"\n\"",
    ];
    for text in malformed {
        let source = format!("return freya.json.decode({})", lua_quote(text));
        let error = expect_err(eval(&realm, &source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "JSON text: {text:?}"
        );
    }
    let duplicates = [
        r#"{"a":1,"a":2}"#,
        r#"{"a":1,"\u0061":2}"#,
        r#"{"x":{"a":1,"a":2}}"#,
        r#"{"":1,"":2}"#,
    ];
    for text in duplicates {
        let source = format!("return freya.json.decode({})", lua_quote(text));
        let error = expect_err(eval(&realm, &source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "duplicate JSON text: {text}"
        );
        assert!(
            error.message().contains("duplicate"),
            "the duplicate-key reason was lost for {text}: {}",
            error.message()
        );
    }
    realm.shutdown();
}

#[test]
fn deep_json_input_is_rejected_without_stack_overflow_or_realm_damage() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(eval(
        &realm,
        r#"return freya.json.decode(string.rep("[", 50000) .. "0" .. string.rep("]", 50000))"#,
    ));
    assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    let value = expect_ok(eval(&realm, "return 'still alive'"));
    assert_eq!(value, HostValue::String("still alive".to_owned()));
    realm.shutdown();
}

#[test]
fn json_decode_enforces_whole_value_and_total_string_budgets() {
    let limits = ValueLimits {
        max_total_values: 4,
        ..ValueLimits::default()
    };
    let host = host_with_limits(limits);
    let realm = expect_ok(host.start_realm());
    for source in [
        "return freya.json.decode('[1,2,3,4]')",
        "return freya.json.decode('{\"a\":1,\"b\":2}')",
    ] {
        let error = expect_err(eval(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueLimitExceeded,
            "source: {source}"
        );
    }
    let ok = expect_ok(eval(&realm, "return freya.json.decode('[1,2,3]')"));
    assert_eq!(
        ok,
        HostValue::Array(vec![
            HostValue::Integer(1),
            HostValue::Integer(2),
            HostValue::Integer(3),
        ])
    );
    realm.shutdown();

    let limits = ValueLimits {
        max_total_string_bytes: 8,
        ..ValueLimits::default()
    };
    let host = host_with_limits(limits);
    let realm = expect_ok(host.start_realm());
    for source in [
        "return freya.json.decode('[\"abcd\",\"efgh\",\"i\"]')",
        "return freya.json.decode('{\"abcd\":\"efgh\",\"i\":1}')",
    ] {
        let error = expect_err(eval(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueLimitExceeded,
            "source: {source}"
        );
    }
    let ok = expect_ok(eval(
        &realm,
        "return freya.json.decode('{\"abcd\":\"efg\"}')",
    ));
    assert_eq!(
        ok,
        HostValue::map([("abcd".to_owned(), HostValue::String("efg".to_owned()))])
    );
    realm.shutdown();
}

#[test]
fn json_conversions_enforce_value_limits_in_both_directions() {
    let host = host_with_limits(ValueLimits::new(2, 2, 8));
    let realm = expect_ok(host.start_realm());
    for source in [
        r#"return freya.json.encode({ a = { b = { c = 1 } } })"#,
        r#"return freya.json.encode({ 1, 2, 3 })"#,
        r#"return freya.json.encode({ a = 1, b = 2, c = 3 })"#,
        r#"return freya.json.encode(string.rep("a", 9))"#,
        r#"return freya.json.encode({ [string.rep("a", 9)] = 1 })"#,
    ] {
        let error = expect_err(eval(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueLimitExceeded,
            "source: {source}"
        );
    }
    for json in [
        "[[[]]]",
        "[1,2,3]",
        "{\"a\":1,\"b\":2,\"c\":3}",
        "\"123456789\"",
        "{\"123456789\":1}",
    ] {
        let source = format!("return freya.json.decode({})", lua_quote(json));
        let error = expect_err(eval(&realm, &source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueLimitExceeded,
            "JSON text: {json}"
        );
    }
    let string = expect_ok(eval(
        &realm,
        &format!("return freya.json.decode({})", lua_quote("\"12345678\"")),
    ));
    assert_eq!(string, HostValue::String("12345678".to_owned()));
    let array = expect_ok(eval(
        &realm,
        &format!("return freya.json.decode({})", lua_quote("[1,2]")),
    ));
    assert_eq!(
        array,
        HostValue::Array(vec![HostValue::Integer(1), HostValue::Integer(2)])
    );
    let object = expect_ok(eval(
        &realm,
        &format!(
            "return freya.json.decode({})",
            lua_quote("{\"a\":1,\"b\":2}")
        ),
    ));
    assert_eq!(
        object,
        HostValue::map([
            ("a".to_owned(), HostValue::Integer(1)),
            ("b".to_owned(), HostValue::Integer(2)),
        ])
    );
    realm.shutdown();
}

#[test]
fn json_decode_options_are_closed() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    for source in [
        r#"return freya.json.decode("{}", {})"#,
        r#"return freya.json.decode("{}", nil)"#,
    ] {
        let value = expect_ok(eval(&realm, source));
        assert_eq!(
            value,
            HostValue::Map(Default::default()),
            "source: {source}"
        );
    }
    for source in [
        r#"return freya.json.decode("{}", { indent = true })"#,
        r#"return freya.json.decode("{}", { [1] = true })"#,
        r#"return freya.json.decode("{}", { [string.char(255)] = true })"#,
        r#"return freya.json.decode("{}", "options")"#,
        r#"return freya.json.decode("{}", 1)"#,
    ] {
        let error = expect_err(eval(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "source: {source}"
        );
    }
    let error = expect_err(eval(
        &realm,
        r#"return freya.json.decode("{}", { indent = true })"#,
    ));
    assert!(error.message().contains("unknown"));
    assert!(error.message().contains("indent"));
    realm.shutdown();
}

#[test]
fn freya_json_is_immutable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let value = expect_ok(eval(
        &realm,
        r#"
        local encode_rejected = pcall(function()
            freya.json.encode = function() end
        end)
        local module_rejected = pcall(function()
            freya.json = {}
        end)
        return {
            encode = type(freya.json.encode),
            decode = type(freya.json.decode),
            encode_rejected = encode_rejected,
            module_rejected = module_rejected,
        }
        "#,
    ));
    assert_eq!(
        value.get("encode"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(
        value.get("decode"),
        Some(&HostValue::String("function".to_owned()))
    );
    assert_eq!(value.get("encode_rejected"), Some(&HostValue::Bool(false)));
    assert_eq!(value.get("module_rejected"), Some(&HostValue::Bool(false)));
    realm.shutdown();
}

#[test]
fn json_representation_rules_for_null_and_empty_tables_are_documented_in_behavior() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let source = format!(
        r#"
        local empty_encoded = freya.json.encode({{}})
        local nil_encoded = freya.json.encode(nil)
        local root_null = freya.json.decode({root_null})
        local object_null = freya.json.decode({object_null})
        local array_null = freya.json.decode({array_null})
        local empty_array_reencoded = freya.json.encode(freya.json.decode({empty_array}))
        return {{
            empty_encoded = empty_encoded,
            nil_encoded = nil_encoded,
            root_is_nil = root_null == nil,
            null_object_empty = next(object_null) == nil,
            null_object_reencoded = freya.json.encode(object_null),
            array_first = array_null[1],
            array_second_is_nil = array_null[2] == nil,
            array_third = array_null[3],
            empty_array_reencoded = empty_array_reencoded,
        }}
        "#,
        root_null = lua_quote("null"),
        object_null = lua_quote(r#"{"a":null}"#),
        array_null = lua_quote("[1,null,2]"),
        empty_array = lua_quote("[]"),
    );
    let value = expect_ok(eval(&realm, &source));
    assert_eq!(
        value.get("empty_encoded"),
        Some(&HostValue::String("{}".to_owned()))
    );
    assert_eq!(
        value.get("nil_encoded"),
        Some(&HostValue::String("null".to_owned()))
    );
    assert_eq!(value.get("root_is_nil"), Some(&HostValue::Bool(true)));
    assert_eq!(value.get("null_object_empty"), Some(&HostValue::Bool(true)));
    assert_eq!(
        value.get("null_object_reencoded"),
        Some(&HostValue::String("{}".to_owned()))
    );
    assert_eq!(value.get("array_first"), Some(&HostValue::Integer(1)));
    assert_eq!(
        value.get("array_second_is_nil"),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(value.get("array_third"), Some(&HostValue::Integer(2)));
    assert_eq!(
        value.get("empty_array_reencoded"),
        Some(&HostValue::String("{}".to_owned()))
    );
    realm.shutdown();
}
