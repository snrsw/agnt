# Operations

* [Start](/operations/start.md) - Typing a task and pressing Enter begins a new session in the current directory, in whichever way the provider supports.
* [Attach and resume](/operations/attach-and-resume.md) - Handing the terminal to the official CLI for a live session (attach) or a saved conversation (resume), then taking it back.
* [Reply from the list](/operations/reply.md) - Sending the prompt's text into the selected session with Ctrl+S, through each provider's own way of continuing it, without taking the terminal.
* [Approve from the list](/operations/approve.md) - Answering a session's permission prompt from agnt's list, through the tools' own PermissionRequest hook that `agnt hook install` adds, without attaching.
* [Hide and delete](/operations/hide-and-delete.md) - Hiding removes a row from agnt's list only; deleting removes the session for good through the provider's CLI.
