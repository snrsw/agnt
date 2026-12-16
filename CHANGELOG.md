# Changelog

## [0.0.9](https://github.com/snrsw/agnt/compare/0.0.8...0.0.9) - 2026-12-16

### Other Changes
- 🐛(release): keep the crate version in step with the release tag by @snrsw in https://github.com/snrsw/agnt/pull/45
- ✨(codex): observe, attach and stop through the Codex daemon by @snrsw in https://github.com/snrsw/agnt/pull/43
- 🐛(ui): scroll the conversation pane with the wheel over it by @snrsw in https://github.com/snrsw/agnt/pull/47
- ✨(ui): show tool calls, times and what the session needs in the conversation pane by @snrsw in https://github.com/snrsw/agnt/pull/48
- ✨(reply): send the prompt's text to the selected session with Ctrl+S by @snrsw in https://github.com/snrsw/agnt/pull/49

## [0.0.8](https://github.com/snrsw/agnt/compare/0.0.7...0.0.8) - 2026-12-13

### Other Changes
- 📝(capabilities): say preview is unsupported for Claude too, with current reasons by @snrsw in https://github.com/snrsw/agnt/pull/38
- 📝 Stop pointing at the untracked design doc and P0 validation notes by @snrsw in https://github.com/snrsw/agnt/pull/39
- 📝(adr): accept ADR-0001 and record how each condition was settled by @snrsw in https://github.com/snrsw/agnt/pull/41
- 🐛(claude): list interactive sessions instead of failing the whole listing by @snrsw in https://github.com/snrsw/agnt/pull/44
- ✨(links): suggest a session's PR from its branch through gh by @snrsw in https://github.com/snrsw/agnt/pull/42

## [0.0.7](https://github.com/snrsw/agnt/compare/0.0.6...0.0.7) - 2026-12-11

### Other Changes
- 🐛 Take pastes whole, let Ctrl+C clear first, select rows with the mouse by @snrsw in https://github.com/snrsw/agnt/pull/23
- ♻️ Delete with Delete → Enter, drop the Ctrl+X row menu by @snrsw in https://github.com/snrsw/agnt/pull/25
- 🐛(resume): run resume in the session's own directory by @snrsw in https://github.com/snrsw/agnt/pull/26
- 🐛(delete): stop a held Backspace or an empty answer from deleting a session by @snrsw in https://github.com/snrsw/agnt/pull/27
- ✨(refresh): keep the list and conversation current without Ctrl+R by @snrsw in https://github.com/snrsw/agnt/pull/28
- ✨(list): show each live session's branch and uncommitted work by @snrsw in https://github.com/snrsw/agnt/pull/29
- ✨(list): tell the terminal when a session starts waiting on you by @snrsw in https://github.com/snrsw/agnt/pull/30
- ✨(list): answer a session's permission request from the list by @snrsw in https://github.com/snrsw/agnt/pull/31
- ✨(hook): add and remove the permission hook with agnt hook install / uninstall by @snrsw in https://github.com/snrsw/agnt/pull/32

## [0.0.6](https://github.com/snrsw/agnt/compare/0.0.5...0.0.6) - 2026-12-05

### Other Changes
- ✨(prompt): move the caret with the arrow keys in the task prompt by @snrsw in https://github.com/snrsw/agnt/pull/18
- ✨(prompt): break the line in a task with Shift+Enter by @snrsw in https://github.com/snrsw/agnt/pull/20
- ✨(ui): render markdown in the conversation pane by @snrsw in https://github.com/snrsw/agnt/pull/21
- ♻️(keys): put row operations behind Ctrl+X, merge show toggles, unify dialogs by @snrsw in https://github.com/snrsw/agnt/pull/22

## [0.0.5](https://github.com/snrsw/agnt/compare/0.0.4...0.0.5) - 2026-12-02

### Other Changes
- 💬(attach): tell the user Ctrl+Z returns to agnt from an attached Claude session by @snrsw in https://github.com/snrsw/agnt/pull/16

## [0.0.4](https://github.com/snrsw/agnt/compare/0.0.3...0.0.4) - 2026-11-21

### Other Changes
- 🐛 Fetch the state of a session right after starting it by @snrsw in https://github.com/snrsw/agnt/pull/14

## [0.0.3](https://github.com/snrsw/agnt/compare/0.0.2...0.0.3) - 2026-10-28

### Other Changes
- 🐛 Drop x86_64-darwin so the FlakeHub publish succeeds by @snrsw in https://github.com/snrsw/agnt/pull/12

## [0.0.2](https://github.com/snrsw/agnt/compare/0.0.1...0.0.2) - 2026-10-24

### Other Changes
- 📝: add an OKF concept bundle explaining agnt's concepts by @snrsw in https://github.com/snrsw/agnt/pull/7
- ✨ Publish agnt to FlakeHub as an installable package by @snrsw in https://github.com/snrsw/agnt/pull/9
- 🔧 Update Rust to 1.99.0 by @snrsw in https://github.com/snrsw/agnt/pull/10
- ✅ Fix the flaky device attributes test on macOS by @snrsw in https://github.com/snrsw/agnt/pull/11

## [0.0.1](https://github.com/snrsw/agnt/commits/0.0.1) - 2026-10-18

### Other Changes
- ✨: scaffold agnt from the design doc and ADR-0001 by @snrsw in https://github.com/snrsw/agnt/pull/1
- 👷: Add tagpr release settings by @snrsw in https://github.com/snrsw/agnt/pull/4
- ✨: Show the selected session's conversation beside the list by @snrsw in https://github.com/snrsw/agnt/pull/5
