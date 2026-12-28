use super::*;
fn panel(id: &'static str, layout: Layout) -> Panel<'static> {
    Panel {
        id,
        name: id,
        layout,
        kind: Kind::Alternative,
        impact: "Simplifies review",
        keyboard: "Use Tab",
        narrow: "Single column",
        tradeoff: "Extra scrolling",
    }
}
fn render(panels: &[Panel<'_>]) -> Result<Artifact> {
    Comparison {
        scope: "Prototype <unsafe>",
        baseline: &"a".repeat(40),
        panels,
    }
    .render()
}
#[test]
fn rejects_missing_baseline_duplicate_options_and_missing_notes() {
    let mut cards = [
        panel("current", Layout::List),
        panel("focus", Layout::Focus),
        panel("stages", Layout::Stages),
        panel("timeline", Layout::Timeline),
        panel("extra", Layout::WithoutFeature),
    ];
    assert!(render(&cards[..3]).is_err());
    cards[0].kind = Kind::Current;
    assert!(render(&cards[..2]).is_err());
    assert!(render(&cards).is_err());
    assert!(render(&cards[..3]).is_ok());
    cards[2].id = "focus";
    assert!(render(&cards[..3]).is_err());
    cards[2].id = "stages";
    cards[2].layout = Layout::Focus;
    assert!(render(&cards[..3]).is_err());
    cards[2].layout = Layout::Stages;
    cards[1].kind = Kind::Current;
    assert!(render(&cards[..3]).is_err());
    cards[1].kind = Kind::Alternative;
    cards[1].keyboard = "";
    assert!(render(&cards[..3]).is_err());
}
#[test]
fn escapes_text_and_binds_each_layout_and_note_to_the_artifact() {
    let mut cards = [
        panel("base", Layout::WithoutFeature),
        panel("list", Layout::List),
        panel("focus", Layout::Focus),
        panel("timeline", Layout::Timeline),
    ];
    cards[0].kind = Kind::Current;
    cards[1].name = "<script>untrusted()</script>";
    let artifact = render(&cards).unwrap();
    assert_eq!(artifact.options, ["base", "list", "focus", "timeline"]);
    assert_eq!(artifact.digest, render(&cards).unwrap().digest);
    assert!(artifact.html.contains("&lt;script&gt;"));
    assert!(!artifact.html.contains("<script"));
    assert!(artifact.html.contains("default-src 'none'"));
    assert!(artifact.html.contains("No goal view yet"));
    assert_eq!(artifact.html.matches("data-kind='Current'").count(), 1);
    cards[2].impact = "Different action";
    assert_ne!(artifact.digest, render(&cards).unwrap().digest);
    cards[2].id = "x' autofocus";
    assert!(render(&cards).is_err());
}
#[test]
fn invisible_labels_and_markup_in_baseline_are_rejected() {
    let mut cards = [
        panel("current", Layout::List),
        panel("focus", Layout::Focus),
        panel("next", Layout::Stages),
    ];
    cards[0].kind = Kind::Current;
    cards[1].name = "current\u{200b}";
    assert!(render(&cards).is_err());
    cards[1].name = "Focus";
    assert!(Comparison {
        scope: "test",
        baseline: "</code><b>",
        panels: &cards
    }
    .render()
    .is_err());
}

#[test]
fn verify_bytes_requires_the_exact_nonempty_screenshot() {
    let capture = |data: &[u8]| Capture {
        width: 390,
        screenshot: format!("artifact://sha256/{:x}", Sha256::digest(data)),
        interaction: "Open details".into(),
        mismatch: None,
    };
    let mobile = capture(b"mobile");
    assert!(mobile.verify_bytes(b"mobile").is_ok());
    assert!(mobile.verify_bytes(b"desktop").is_err());
    assert!(capture(b"").verify_bytes(b"").is_err());
}
