use super::vars;
use crate::{VariableRef, When};
use strata_types::Code;

#[test]
fn precedence_grouping_negation_and_comparison_primaries() {
    for (source, expected) in [
        ("1 || 0 && 0", true),
        ("(1 || 0) && 0", false),
        ("!0 && 0 || 0", false),
        ("!(0 && 0) || 0", true),
        ("!!1 && ! ! ! 0", true),
        ("! 'a' == 'b'", true),
        ("!(1 != 1)", true),
        (" \t (0||0||1) && 1 && (0 || !1) \n", false),
    ] {
        assert_eq!(
            When::parse(source).unwrap().evaluate(&vars(&[])).unwrap(),
            expected,
            "{source}"
        );
    }
}

#[test]
fn truth_is_exact_and_case_sensitive() {
    let when = When::parse("v").unwrap();
    for (text, expected) in [
        ("", false),
        ("false", false),
        ("0", false),
        ("1", true),
        ("00", true),
        ("False", true),
        (" false ", true),
        (" ", true),
        ("null", true),
        ("no", true),
    ] {
        assert_eq!(
            when.evaluate(&vars(&[("v", text)])).unwrap(),
            expected,
            "{text:?}"
        );
    }
    assert!(
        When::parse(r#"!'' && !"false" && !0 && 'False' && -1"#)
            .unwrap()
            .evaluate(&vars(&[]))
            .unwrap()
    );
}

#[test]
fn string_comparisons_keep_integer_spelling_and_literal_contents() {
    for source in [
        "0 == '0'",
        "01 != 1",
        "-42 == '-42'",
        "12345678901234567890123456789 != 0",
        r#""ok" == 'ok' && 'OK' != "ok""#,
        r#""don't" == 'don\'t' && '"' == "\"""#,
        r#"'文\\本\n' == "文\\本\n""#,
        r#"'x || y' != "{{not_a_ref}}""#,
    ] {
        let when = When::parse(source).unwrap();
        assert!(when.references().is_empty());
        assert!(when.evaluate(&vars(&[])).unwrap(), "{source}");
    }
}

#[test]
fn variables_and_dotted_operands_use_template_lookup_rules() {
    let mut bindings = vars(&[
        ("verdict", r#"{"status":"ok","valid":false}"#),
        ("channel", "stable"),
        ("items", r#"[{"name":"stable"}]"#),
        ("review", r#"{"blocking":0,"round":1}"#),
    ]);
    let when = When::parse(r#"verdict.status == "ok" && channel != "beta""#).unwrap();
    assert!(when.evaluate(&bindings).unwrap());
    let paths = When::parse(
        "!verdict.valid && items.0.name == channel && items.length == review.round && !review.blocking",
    ).unwrap();
    assert!(paths.evaluate(&bindings).unwrap());
    bindings.insert("verdict.status".into(), "blocked".into());
    assert!(!when.evaluate(&bindings).unwrap());
    for source in [
        "unset",
        "!unset",
        "items.1.name == channel",
        "channel.length",
        "0 != missing",
    ] {
        assert_eq!(
            When::parse(source)
                .unwrap()
                .evaluate(&bindings)
                .unwrap_err()
                .code,
            Code::CheckFailed,
            "{source}"
        );
    }
}

#[test]
fn references_include_both_sides_and_short_circuited_branches() {
    let when = When::parse("1 || x == data.0.name && !x || 'false' == y").unwrap();
    assert_eq!(
        when.references(),
        [
            VariableRef::Name("x"),
            VariableRef::Path {
                root: "data",
                path: "0.name"
            },
            VariableRef::Name("x"),
            VariableRef::Name("y"),
        ]
    );
    assert!(when.evaluate(&vars(&[])).unwrap());
    assert!(
        !When::parse("0 && missing")
            .unwrap()
            .evaluate(&vars(&[]))
            .unwrap()
    );
}

#[test]
fn parse_rejects_bad_tokens_missing_operands_and_trailing_input() {
    for source in [
        "",
        "  ",
        "!",
        "()",
        "(a",
        "a)",
        "(a) == b",
        "a == (b)",
        "a == !b",
        "a = b",
        "a <> b",
        "a > 1",
        "a == b == c",
        "a !=",
        "a &&",
        "|| b",
        "a | b",
        "a & b",
        "a b",
        "x.0.",
        ".x",
        "a..b",
        "2foo",
        "1.5",
        "a:/yes/",
        "{{x}}",
        "'abc",
        "\"abc",
        r#""bad\q""#,
        "1 || (0 && )",
    ] {
        assert_eq!(
            When::parse(source).unwrap_err().code,
            Code::InvalidInput,
            "{source:?}"
        );
    }
}

#[test]
fn deeply_nested_parentheses_fail_cleanly_and_flat_chains_do_not_recurse() {
    assert!(When::parse(&"(".repeat(1000)).is_err());
    let source = format!("{}{}1", "0 || ".repeat(2000), "!".repeat(2000));
    assert!(When::parse(&source).unwrap().evaluate(&vars(&[])).unwrap());
}
