# Offline UX comparisons

The opt-in API covers the goal task fixture and scheduler reservation. A comparison has three or four panels in total. The first is the explicitly identified current path, including the no-feature path for a new capability. The others use different layouts. IDs, names and the notes on accessibility, small screens, impact and trade-offs are required.

## Inspect the example

Run `cargo run --locked -p airoom-core --example ux_comparison` and redirect standard output to an HTML file in a private directory outside the product checkout. Add `-- --three` for the three-panel version. The example prints the SHA-256 of the exact HTML bytes to standard error. Its baseline and content are synthetic.

Open the result offline. Tab to the state picker, use arrow keys to compare the ready, loading, empty and error states across all options, then Tab to the expandable list in the focus layout. The option IDs remain the same on narrow screens. No JavaScript, external fonts or network requests are required. Use only approved synthetic copy. HTML escaping does not make sensitive input public.

## Host sequence

1. Authenticate the policy editor. Before submitting an affected unit, call `Scheduler::review_design` with the exact goal revision, logical unit ID, classification, rationale, UX resident, decision authority and expected review version. Start at version zero. For a visible unit, register the hold with no comparison **before** generating a proposal. Internal units can proceed independently.
2. Render a `Comparison` using the actual pinned goal baseline. Save the HTML outside the checkout. Submit the same structured input to the scheduler at the current review version. It recomputes the digest and binds it to the resident version, criterion, unit, rationale and authority. The returned decision is a normal UX ticket. A repeated request at the current version reuses it. Reconnect with `design_review`.
3. Verify the saved bytes against the digest. Authenticate the decision maker separately and call `choose_design` with the exact review and option ID. Choosing the current path keeps implementation on hold. An alternative releases only that registered unit for normal scheduler admission. A generic answer alone cannot set the UX selection.
4. Register changed designs before reservation. The previous selection is discarded and callbacks from older generations fail. Already reserved work must go through existing supervision. A changed UX binding blocks the old decision.

This first increment covers explicitly registered scheduler units. It does not infer visibility from patches, gate unscheduled writers, release running leases, verify the finished UI or implement bounded visual repairs. The host remains responsible for classifying new units, authenticating actors and storing the exact reviewed artifact.

Run `cargo test --locked -p airoom-core --lib ux` to exercise validation, scope changes and independent backend admission.
