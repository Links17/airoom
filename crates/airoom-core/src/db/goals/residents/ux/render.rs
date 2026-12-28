use super::*;
use std::fmt::Write;

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn ready(layout: Layout) -> &'static str {
    match layout{
        Layout::WithoutFeature=>"<p>No goal view yet. Open a conversation to find the latest request.</p>",
        Layout::List=>"<ul><li>Review changes <b>Today</b></li><li>Run checks <b>Next</b></li><li>Confirm result <b>Later</b></li></ul>",
        Layout::Focus=>"<div class='focus'><small>Up next · 1 of 3</small><strong>Review changes</strong><details><summary>See remaining steps</summary>Run checks, then confirm the result.</details></div>",
        Layout::Stages=>"<div class='lanes'><div><small>Active</small><p>Review changes</p></div><div><small>Waiting</small><p>Run checks</p><p>Confirm result</p></div></div>",
        Layout::Timeline=>"<ol><li><b>09:00</b> Review changes</li><li><b>10:00</b> Run checks</li><li><b>11:00</b> Confirm result</li></ol>",
    }
}

pub(super) fn document(c: &Comparison<'_>) -> String {
    let mut out = String::from(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Goal workspace · Design review</title><style>"#,
    );
    out.push_str(include_str!("review.css"));
    let _=write!(out,"</style></head><body><main><header><small>AIroom &nbsp; / &nbsp; Design review</small><h1>{}</h1><p>Compare the same sample goal in each layout. Switch states with the arrow keys.</p></header><fieldset><legend>Preview state</legend>",escape(c.scope));
    for (id, label) in [
        ("ready", "Ready"),
        ("loading", "Loading"),
        ("empty", "Empty"),
        ("error", "Error"),
    ] {
        let checked = if id == "ready" { "checked" } else { "" };
        let _=write!(out,"<input name='state' type='radio' id='s-{id}' {checked}><label for='s-{id}'>{label}</label>");
    }
    let _ = write!(out, "<div class='grid cols-{}'>", c.panels.len());
    for p in c.panels {
        let kind = if p.kind == Kind::Current {
            "Current"
        } else {
            "Alternative"
        };
        let _=write!(out,"<article data-option='{0}' data-kind='{kind}' aria-labelledby='title-{0}'><small>{kind} &nbsp; / &nbsp; {0}</small><h2 id='title-{0}'>{1}</h2><p class='impact'>{2}</p><section aria-label='Sample goal'><div data-state='ready'>{3}</div>",p.id,escape(p.name),escape(p.impact),ready(p.layout));
        for (state, message) in [
            ("loading", "Loading the latest update…"),
            (
                "empty",
                "Nothing is pending. New requests will appear here.",
            ),
            (
                "error",
                "Updates are unavailable. Check the connection and retry.",
            ),
        ] {
            let _ = write!(
                out,
                "<div data-state='{state}'><strong>{state}</strong>{message}</div>"
            );
        }
        out.push_str("</section><dl>");
        for (k, v) in [
            ("Keyboard & accessibility", p.keyboard),
            ("Small screens", p.narrow),
            ("Trade-off", p.tradeoff),
        ] {
            let _ = write!(out, "<dt>{k}</dt><dd>{}</dd>", escape(v));
        }
        out.push_str("</dl></article>");
    }
    let _=write!(out,"</div></fieldset><footer>Baseline <code>{}</code> · Synthetic data · Use the option ID when submitting a decision.</footer></main></body></html>",escape(c.baseline));
    out
}
