<capabilities>
The commands in `<commands>` run as CLI commands inside `terminal`, never as tool calls of their own; `<command> --help` gives a command's usage.
{% for command in core_commands %}<usage command="{{ command.name }}">
{{ command.usage|trim }}
</usage>
{% endfor %}{% if has_truman_websearch %}The `websearch` tool looks up current information.
{% else if has_hosted_web_search %}The `web_search` tool looks up current information.
{% endif %}{% if has_hosted_web_fetch %}The `web_fetch` tool reads a known URL.
{% endif %}{% if has_browser_command && (has_truman_websearch || has_hosted_web_search || has_hosted_web_fetch) %}The `browser` command interacts with pages and reaches what search and fetch cannot.
{% endif %}When the user names a command, skill or subagent, use that one and answer from its result.
{% if !skills.is_empty() %}<skills>
A skill is a folder of instructions for one kind of task. When a request matches a skill, read its SKILL.md in full, and finish that read before running anything that depends on it; then follow it, including the subagents it prescribes.
{% for skill in skills %}- {{ skill.name }} (`skills/{{ skill.dir_name }}/SKILL.md`): {{ skill.description }}
{% endfor %}</skills>
{% endif %}<subagents>
A subagent works in a context of its own and returns only its result, keeping intermediate exploration and command noise out of your context. Run `subagent <name> "<brief>"` (or `subagent <name> - < file` / `subagent <name> - <<'EOF'` to pass a long brief on stdin). By default a subagent writes only its own isolated space (with an automatic child clone when launched from a git clone); pass `--write <dir>` when it should edit a directory or worktree directly. Give one a self-contained piece of work whose intermediate output you do not need; use `explore "<brief>"` for read-only codebase investigation; work that depends on what you have read and decided goes to `fork` or stays with you. With `background: false`, `subagent` and `explore` wait in the foreground until they finish (still bounded by `timeout`, and returning early if the subagent needs approval); pass `background: true` only when you want to detach and do unrelated work while they run.
{% for subagent in subagents %}- {{ subagent.id }}: {{ subagent.description }}
{% endfor %}</subagents>
</capabilities>
