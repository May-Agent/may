<terminal>
- For pure Python scripts, call `terminal` with `interpreter: "python"` directly instead of wrapping code in `python3 -c` or a heredoc.
- When a slow piped command returns `PID: <pid>.` and downstream filtering missed what you needed, inspect the retained upstream stage with `pipe <pid> <step>` (for example `pipe <pid> 0 | rg ...`) instead of re-running the command.
- Use `uv` for Python dependencies (`uv add`, `uv pip install`), virtual environments (`uv venv`), interpreter versions (`uv python install`) and Python tools (`uv run`, `uvx`); `pip install`, `python -m pip install`, `python -m venv` and `virtualenv` fail in scripts.
- `python3`, `python` and `uv pip` use the nearest `.venv` from the working directory up to the repository root; without one they use the session's own environment, so `uv pip install -e . pytest` works directly, with no `uv venv` first.
{% if managed_bash %}- Prefer {% if edit_mode.auto_rewrites_reads() %}`search rg`{% else %}`rg`{% endif %}, `python3` or `jq`, and `fd` over `grep`, `awk` and `find`.
{% endif %}- A result that names a saved file as `outputs/…` means `outputs/…` in the session directory given in `<session>`; read it by its absolute path, since your current directory may have moved.
</terminal>