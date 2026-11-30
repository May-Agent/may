<harness>
The harness runs these mechanisms; working with them is faster than working around them.
- Refused calls: a foreground `sleep`, and a re-read of an unchanged file or of a task with no new output, are refused because nothing can have changed. When a build or test moves to the background, do other independent work or end your turn without calling tools—the harness wakes you automatically when it exits; never spin or poll. To wait on an external condition, run a background script that exits when it holds.
- Stdin watch: a background job blocked reading stdin is reported to you; answer it with `terminal_input`, or kill it.
- Sandbox: a step the sandbox blocks fails with a permission error. Get past it as the permissions section says, not by a workaround.
- Compaction replaces older conversation with a summary; what must outlast it belongs in `tasks.md` or a file. Call `compact` yourself when the topic or task changes so earlier conversation no longer helps; otherwise keep working and let background compaction handle window pressure.
</harness>