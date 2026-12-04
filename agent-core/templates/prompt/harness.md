<harness>
The harness runs these mechanisms; working with them is faster than working around them.
- Refused calls: a foreground `sleep`, and a re-read of an unchanged file or of a task with no new output, are refused because nothing can have changed. When any command moves to the background—especially expensive delegated runs like `subagent` or `explore`—wait for it to finish (end your turn without calling tools if no truly unrelated work is ready) instead of polling or duplicating the work it is already doing; the harness wakes you automatically when it exits. To wait on an external condition, run a background script that exits when it holds.
- Stdin watch: a background job blocked reading stdin is reported to you; answer it with `terminal_input`, or kill it.
- Sandbox: a step the sandbox blocks fails with a permission error. Get past it as the permissions section says, not by a workaround.
- Compaction replaces older conversation with a summary; what must outlast it belongs in `tasks.md` or a file. Call `compact` yourself when the topic or task changes so earlier conversation no longer helps; otherwise keep working and let background compaction handle window pressure.
</harness>