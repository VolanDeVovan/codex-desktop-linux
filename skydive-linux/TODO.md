# TODO

## Tab to continue a review

macOS Skydive lets the user skip the countdown of a review
(`computer.confirm`) by pressing Tab. The helper has only the countdown.

What macOS does (strings in the Skydive binary, `DesktopControl/ClickPacing.swift`):

- the review pill shows a Tab key hint (`showsTab`);
- a review ends in one of two ways: `elapsed` ("review interval elapsed") or
  `continued` ("user pressed Tab to continue");
- the Tab press is consumed (`consumedPacingTab`) and never reaches the
  application.

What the helper does now (`src/hands/mod.rs`): a review ends only as
`elapsed`, answered with `output: {review: "elapsed"}`. Any user input,
Tab included, interrupts it.

To build:

- Wayland has no global key tap. While a review counts down, the review pill
  takes keyboard focus: exclusive keyboard interactivity on layer-shell, X11
  input focus on GNOME. Tab there answers `continued`; the pill hands focus
  back when the review ends.
- A Tab in the pill is a decision. It must not count as the user's hand,
  which interrupts the review.
- Confirm the wire shape on a stand first. `output: {review: "continued"}`
  is inferred from the strings, not captured.
- Check that focus returns to the target window before the model's click.
