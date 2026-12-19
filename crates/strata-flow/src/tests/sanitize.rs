use crate::clean_text;

#[test]
fn strips_csi_osc_charset_and_two_character_escapes() {
    let raw = "\u{1b}[1;31mred\u{1b}[0m \u{1b}]0;title\u{7}osc-bel \u{1b}]8;;https://x\u{1b}\\link\u{1b}]8;;\u{1b}\\ \u{1b}(Bcharset \u{1b}=keypad";
    assert_eq!(clean_text(raw), "red osc-bel link charset keypad");
}

#[test]
fn normalizes_line_endings_and_drops_other_control_characters() {
    assert_eq!(
        clean_text("a\r\nb\rc\n\td\u{0}\u{7}\u{8}\u{7f}e\u{85}f"),
        "a\nb\nc\n\tdef"
    );
}

#[test]
fn keeps_text_and_does_not_trim() {
    assert_eq!(clean_text("  héllo 世界 ✓\n\n"), "  héllo 世界 ✓\n\n");
    assert_eq!(clean_text(""), "");
}

#[test]
fn unterminated_sequences_consume_to_the_end() {
    assert_eq!(clean_text("ok\u{1b}[12"), "ok");
    assert_eq!(clean_text("ok\u{1b}]title"), "ok");
    assert_eq!(clean_text("ok\u{1b}"), "ok");
    assert_eq!(clean_text("ok\u{1b}("), "ok");
}
