# Project guidance

## UI design

For changes to screens, dialogs, forms, buttons, empty states, messages, or theme, follow the egui UI Design skill:
https://github.com/gregorycarnegie/egui-agent-skills/tree/main/skills/egui-ui-design

Before committing GUI changes, use the egui review checklist:
https://github.com/gregorycarnegie/egui-agent-skills/tree/main/skills/egui-review

Project-specific UI constraints:
- This is a Windows desktop battery manager, not a generic dashboard.
- Use Russian labels and a restrained dark-purple palette.
- Keep four clear areas: Overview, Devices, Connect, Settings.
- The Overview must prioritize device state and the next useful action.
- Keep protocol details and calibration controls inside the connection wizard.
- Every asynchronous task needs a visible loading, success, inconclusive, or error state.
- Confirm destructive profile removal.
- Keep body text readable; don't rely on color alone for status.
- Channel diagnostics are read-only HID communication checks, not RF frequency or signal-strength measurements.

## Coding behavior

Follow the Karpathy-inspired principles:
https://github.com/multica-ai/andrej-karpathy-skills

- State assumptions before making non-obvious changes.
- Prefer the smallest implementation that solves the requested task.
- Make changes only where they are needed.
- Define verifiable checks and run them before handoff.

## Reference collections

Use this collection when researching implementation options:
https://github.com/sindresorhus/awesome
