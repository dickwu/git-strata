use super::vars;
use crate::{VariableRef, render_raw, render_shell, scan_template};
use strata_types::Code;

#[test]
fn scan_keeps_spans_roots_paths_patterns_and_repeated_names_in_order() {
    let source = r"开头 {{ name }}{{items.0.name}} {{ver:/v(\d{2}\.\d+)/}} {{ name }}";
    let expressions = scan_template(source).unwrap();
    let references: Vec<_> = expressions.iter().map(|e| e.reference).collect();
    assert_eq!(
        references,
        [
            VariableRef::Name("name"),
            VariableRef::Path {
                root: "items",
                path: "0.name"
            },
            VariableRef::Regex {
                root: "ver",
                pattern: r"v(\d{2}\.\d+)"
            },
            VariableRef::Name("name"),
        ]
    );
    let roots: Vec<_> = references.into_iter().map(VariableRef::root).collect();
    assert_eq!(roots, ["name", "items", "ver", "name"]);
    assert_eq!(&source[expressions[1].span.clone()], "{{items.0.name}}");
    assert_eq!(
        &source[expressions[2].span.clone()],
        r"{{ver:/v(\d{2}\.\d+)/}}"
    );
    assert!(scan_template("{not an expression}").unwrap().is_empty());
}

#[test]
fn regex_extraction_precedes_exact_lookup_and_selects_only_the_first_group() {
    let bindings = vars(&[
        ("ver", "release v1.23.4"),
        ("ver:/v(\\d+)/", "not an exact name"),
    ]);
    for (template, expected) in [
        (r"{{ ver:/v(\d+\.\d+\.\d+)/ }}", "1.23.4"),
        (r"{{ver:/v(\d+)/}}", "1"),
        (r"{{ver:/v(\d+)\.(\d+)/}}", "1"),
        (r"{{ver:/v\d\.\d{2}/}}", "v1.23"),
        (r"{{ver:/v(x)?\d/}}", ""),
        (r"[{{ver:/z\d/}}]", "[]"),
    ] {
        assert_eq!(
            render_raw(template, &bindings).unwrap(),
            expected,
            "{template}"
        );
    }
    assert_eq!(
        render_shell(r"echo {{ ver:/z\d/ }}", &bindings).unwrap(),
        "echo ''"
    );
}

#[test]
fn braces_and_escaped_delimiters_in_patterns_do_not_end_a_span() {
    let bindings = vars(&[("text", "x/}}123"), ("tail", "end\\")]);
    let template = r"{{text:/x\/}}(\d{3})/}}:{{tail:/end\\/}}";
    assert_eq!(render_raw(template, &bindings).unwrap(), "123:end\\");
    // Delimiting a pattern is independent of compiling it for use.
    let invalid = "{{text:/[/}}";
    assert_eq!(
        scan_template(invalid).unwrap()[0].reference,
        VariableRef::Regex {
            root: "text",
            pattern: "["
        }
    );
    assert_eq!(
        render_raw(invalid, &bindings).unwrap_err().code,
        Code::InvalidInput
    );
}

#[test]
fn exact_names_before_paths_and_json_values_as_text() {
    let bindings = vars(&[
        ("session_id", "s-test"),
        (
            "verdict",
            r#"{"status":"ok","n":3,"flag":false,"note":null}"#,
        ),
        ("verdict.status", "exact"),
        (
            "items",
            r#"[{"name":"第一","tags":["a","b"]},{"name":"second"}]"#,
        ),
    ]);
    assert_eq!(
        render_raw("{{\t session_id\n}}:{{verdict.status}}", &bindings).unwrap(),
        "s-test:exact"
    );
    assert_eq!(
        render_raw("{{verdict.n}}/{{verdict.flag}}/{{verdict.note}}", &bindings).unwrap(),
        "3/false/null"
    );
    assert_eq!(
        render_raw(
            "{{items.length}} {{items.0.name}} {{items.1.name}} {{items.0.tags.length}}",
            &bindings
        )
        .unwrap(),
        "2 第一 second 2"
    );
    assert_eq!(
        render_raw("{{items.0.tags}}", &bindings).unwrap(),
        r#"["a","b"]"#
    );
}

#[test]
fn unresolved_names_and_paths_fail_in_both_modes_without_disclosing_values() {
    let bindings = vars(&[("plain", "not-json"), ("items", "[]"), ("verdict", "{}")]);
    for template in [
        "{{plain}}:{{missing}}",
        "# {{missing}}",
        "{{missing:/x/}}",
        "{{missing.0}}",
        "{{plain.field}}",
        "{{items.1}}",
        "{{items.length.extra}}",
        "{{verdict.status}}",
        "{{verdict.length}}",
    ] {
        for render in [render_raw, render_shell] {
            let err = render(template, &bindings).unwrap_err();
            assert_eq!(err.code, Code::CheckFailed, "{template}");
            assert!(!err.to_string().contains("not-json"));
        }
    }
}

#[test]
fn malformed_templates_are_errors_not_literal_fallbacks() {
    for source in [
        "{{",
        "{{ }}",
        "{{ bad name }}",
        "{{x.}}",
        "{{ver:/abc}}",
        "{{x:/a/ extra}}",
        "{{x}} {{y",
    ] {
        assert_eq!(
            scan_template(source).unwrap_err().code,
            Code::InvalidInput,
            "{source}"
        );
    }
}

#[test]
fn raw_is_not_shell_escaped_or_recursively_expanded() {
    let text = "  a 'b' \"c\" $d `e` \\f\n{{other}}  ";
    let bindings = vars(&[("msg", text), ("other", "unused")]);
    assert_eq!(
        render_raw("--message={{msg}}", &bindings).unwrap(),
        format!("--message={text}")
    );
    assert_eq!(
        render_raw("$HOME/${PATH}", &bindings).unwrap(),
        "$HOME/${PATH}"
    );
    let long = "é".repeat(25_000);
    assert_eq!(
        render_shell("'{{msg}}'", &vars(&[("msg", &long)])).unwrap(),
        format!("'{long}'")
    );
}

#[test]
fn shell_protects_the_same_value_in_all_four_contexts() {
    let bindings = vars(&[("x", "a'b \"c\" $d `e` \\f\nnext")]);
    let single = "a'\\''b \"c\" $d `e` \\f\nnext";
    let double = "a'b \\\"c\\\" \\$d \\`e\\` \\\\f\nnext";
    let comment = "a'b \"c\" $d `e` \\f next";
    let source = "'pre{{x}}post' \"{{x}}\" --msg={{x}} # {{x}}\n{{x}}";
    let expected =
        format!("'pre{single}post' \"{double}\" --msg='{single}' # {comment}\n'{single}'");
    assert_eq!(render_shell(source, &bindings).unwrap(), expected);
}

#[test]
fn shell_quotes_extracted_values_but_does_not_lex_the_pattern() {
    let bindings = vars(&[("text", "'a b'"), ("verdict", r#"{"summary":"$cost"}"#)]);
    let source = r#"{{text:/^'(.{3})/}} "{{verdict.summary}}""#;
    assert_eq!(
        render_shell(source, &bindings).unwrap(),
        r#"'a b' "\$cost""#
    );
}

#[test]
fn shell_tracks_word_boundaries_escaped_quotes_and_literal_newlines() {
    let bindings = vars(&[
        ("x", "a b"),
        ("path", "feature/foo-1.2"),
        ("flag", "-n"),
        ("empty", ""),
    ]);
    for (source, expected) in [
        ("{{path}} {{flag}} {{empty}}", "feature/foo-1.2 '-n' ''"),
        (
            "{{path}}#{{x}} foo#{{x}}",
            "feature/foo-1.2#'a b' foo#'a b'",
        ),
        ("# ' {{x}}\n;# \"{{x}}\n{{x}}", "# ' a b\n;# \"a b\n'a b'"),
        (r##"\' {{x}} "\"#{{x}}""##, r##"\' 'a b' "\"#a b""##),
        ("'a'#{{x}} \\#{{x}}", "'a'#'a b' \\#'a b'"),
    ] {
        assert_eq!(
            render_shell(source, &bindings).unwrap(),
            expected,
            "{source}"
        );
    }
    assert!(render_shell(r"\{{x}}", &bindings).is_err());
}

#[test]
fn env_values_expand_dollar_names_around_templates_never_inside_them() {
    use crate::template::render_env;
    let env = |name: &str| match name {
        "HOME" => Some("/Users/me".to_owned()),
        "A_1" => Some("one".to_owned()),
        "TRAP" => Some("{{ secret }}".to_owned()),
        _ => None,
    };
    let bindings = vars(&[("bin", "$HOME/bin"), ("secret", "s3cret")]);
    for (source, expected) in [
        ("$HOME/.cargo/bin:$PATH", "/Users/me/.cargo/bin:"),
        ("${HOME}x ${A_1}_ $A_1_", "/Users/mex one_ "),
        // A value from either side is never expanded by the other.
        ("{{ bin }}:$HOME", "$HOME/bin:/Users/me"),
        ("$TRAP", "{{ secret }}"),
        // Not a name: literal.
        (
            "$ $1 $- ${ ${HOME ${1} cost$",
            "$ $1 $- ${ ${HOME ${1} cost$",
        ),
        ("", ""),
        ("plain", "plain"),
    ] {
        assert_eq!(
            render_env(source, &bindings, &env).unwrap(),
            expected,
            "{source}"
        );
    }
    let error = render_env("{{ missing }}", &bindings, &env).unwrap_err();
    assert_eq!(error.code, Code::CheckFailed);
}

#[test]
fn display_quoting_for_commands_a_human_pastes() {
    use crate::template::{shell_quote, single_quote};
    for plain in [
        "publish",
        "--from",
        "s-zdlxo47f:hub:src",
        "a/b.c",
        "k=v",
        "x@y%z+1,2",
    ] {
        assert_eq!(shell_quote(plain), plain);
    }
    for (word, quoted) in [
        ("", "''"),
        ("two words", "'two words'"),
        ("it's", r"'it'\''s'"),
        ("$HOME", "'$HOME'"),
        ("a;b", "'a;b'"),
        ("*", "'*'"),
        ("~", "'~'"),
        ("é", "'é'"),
        ("line\nbreak", "'line\nbreak'"),
    ] {
        assert_eq!(shell_quote(word), quoted, "{word:?}");
    }
    assert_eq!(single_quote("/tmp/plain"), "'/tmp/plain'");
    assert_eq!(single_quote("/tmp/o'neil"), r"'/tmp/o'\''neil'");
}
