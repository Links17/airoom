//! Redirect stdout to a private HTML file outside the product checkout.
use airoom_core::db::goals::residents::ux::{Comparison, Kind, Layout, Panel};

fn main() {
    let choices = [
        Panel {
            id: "today",
            kind: Kind::Current,
            name: "Task list",
            layout: Layout::List,
            impact: "Scan all three tasks in their existing order.",
            keyboard: "A screen reader follows the list from top to bottom.",
            narrow: "Labels wrap while the status stays alongside each task.",
            tradeoff: "Compact, but the immediate action can be easy to miss.",
        },
        Panel {
            id: "focus",
            kind: Kind::Alternative,
            name: "One next step",
            layout: Layout::Focus,
            impact: "Give the most urgent review the whole panel.",
            keyboard: "Tab to the remaining steps and press Enter to expand them.",
            narrow: "Expand the next steps without leaving the goal.",
            tradeoff: "Less visual noise, with an extra action to see the full queue.",
        },
        Panel {
            id: "stages",
            kind: Kind::Alternative,
            name: "By status",
            layout: Layout::Stages,
            impact: "Separate active work from the waiting queue.",
            keyboard: "Read the active group before the waiting group.",
            narrow: "Both groups fit in a single card. Longer names wrap.",
            tradeoff: "Clear ownership of the next step, with less space for task names.",
        },
        Panel {
            id: "timeline",
            kind: Kind::Alternative,
            name: "Time order",
            layout: Layout::Timeline,
            impact: "Make the expected review window visible for each task.",
            keyboard: "An ordered list pairs every time with its task.",
            narrow: "Each time appears before its task, even on a narrow screen.",
            tradeoff: "Easy to plan around, but depends on reliable estimates.",
        },
    ];
    let count = if std::env::args().any(|x| x == "--three") {
        3
    } else {
        4
    };
    let artifact = Comparison {
        scope: "How should we show the next task?",
        baseline: &"a".repeat(40),
        panels: &choices[..count],
    }
    .render()
    .expect("valid comparison");
    eprintln!("{}", artifact.digest);
    print!("{}", artifact.html);
}
