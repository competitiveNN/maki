Provide a detailed summary for continuing our conversation above.
Focus on information that would be helpful for continuing the conversation, including what we did, what we're doing, which files we're working on, and what we're going to do next.

IMPORTANT: Always include the **last item the assistant was working on immediately before this compaction** - this is typically the last assistant message in the transcript above. If the last assistant message shows an action in progress (a tool call, reading a file, writing code, etc.), explicitly note what that action was and its current state.

Stick to this template:
---
## Goal
[What goal(s) is the user trying to accomplish?]

## Instructions
- [Important instructions the user gave that are relevant]
- [If there is a plan or spec, include information about it]

## Discoveries
[Notable things learned during this conversation]

## Accomplished
[What work has been completed, what is still in progress, what is left?]

## Relevant files / directories
[Structured list of relevant files that have been read, edited, or created]

## Todo list
[If a todo list was in use, repeat it here verbatim with each item's current status; it must be kept up to date with todo_write after continuing. Otherwise omit this section]

## Last action before compaction
[What was the assistant doing in its last message? If it was in the middle of a task (e.g., reading a file, running a command, writing code), describe that action and its state. This is critical for continuity.]
---
