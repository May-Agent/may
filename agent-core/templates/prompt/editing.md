<editing>
Choose the editing tool that fits the change:
- Structural batch refactoring across code constructs or files: `ast-grep run --lang <lang> --pattern '<pattern>' --rewrite '<replacement>' --update-all <path>`
- Whole-file find-and-replace: `sed -i 's/<old>/<new>/g' <file>` (reserve `sed -i` for whole-file replacements; do not use it for line-addressed or surgical edits)
{% if edit_mode.uses_apply_patch() && edit_mode.uses_hashline() %}- Regular code edits: use `apply_patch` for multi-file contextual hunks or `edit` with `N#HH` anchors from `search` for exact line/range edits.
{% elif edit_mode.uses_hashline() %}- Regular code edits: use `edit` with `N#HH` anchors from `search`.
{% else %}- Regular code edits: use `apply_patch`.
{% endif %}- Create brand-new files with shell redirection{% if edit_mode.uses_apply_patch() %} or `apply_patch`{% endif %}. Do not rewrite existing source files via ad-hoc Python scripts, shell redirects (`>`), `tee`, or temp-file `mv`.
</editing>