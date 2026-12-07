#!/usr/bin/env python3
"""Fail if a release.yml step pipes into tee without pipefail.

GitHub runs a step with no `shell:` as `bash -e {0}` (no pipefail), so
`cmd | tee file` returns tee's status. A file-level search for pipefail is
not enough: the Rocky job already sets defaults.run.shell with -o pipefail,
and that must not cover the ubuntu Package or publish steps.
"""
from __future__ import annotations

import re
import sys

TEE = re.compile(r"\|&?\s*(?:\S*/)?tee\b")


HEREDOC = re.compile(r"""<<[-]?[\'"]?(\w+)[\'"]?""")


def split_unquoted_semicolons(line: str) -> list[str]:
    parts: list[str] = []
    buf: list[str] = []
    quote = None
    i = 0
    while i < len(line):
        c = line[i]
        if quote:
            buf.append(c)
            if c == quote:
                quote = None
            elif c == "\\" and i + 1 < len(line):
                buf.append(line[i + 1])
                i += 1
            i += 1
            continue
        if c in ("'", '"'):
            quote = c
            buf.append(c)
        elif c == ";":
            parts.append("".join(buf))
            buf = []
        else:
            buf.append(c)
        i += 1
    parts.append("".join(buf))
    return parts


def set_pipefail_state(line: str, on: bool) -> bool:
    """Update pipefail state after a `set` line.

    An enable (`set -o pipefail`) counts only at column 0, so an indented
    `set` in a conditional or function is not treated as the only enable.
    A disable (`set +o pipefail`) counts at any indent.
    """
    stripped = line.strip()
    if stripped.startswith("#") or not stripped.startswith("set"):
        return on
    tokens = stripped.split()
    if tokens[0] != "set":
        return on
    i = 1
    while i < len(tokens):
        t = tokens[i]
        if len(t) >= 2 and t[0] in "-+" and t[1] != t[0]:
            sign = t[0]
            chars = t[1:]
            j = 0
            while j < len(chars):
                if chars[j] == "o":
                    arg = chars[j + 1 :]
                    if not arg:
                        i += 1
                        arg = tokens[i] if i < len(tokens) else ""
                    if arg == "pipefail":
                        if sign == "+":
                            on = False
                        elif not line.startswith((" ", "\t")):
                            on = True
                    break
                j += 1
        i += 1
    return on


def heredoc_tag(line: str) -> str | None:
    m = HEREDOC.search(line)
    return m.group(1) if m else None


def script_tee_steps_have_pipefail(script: str, initial_on: bool = False) -> bool:
    """True if every `| tee` is reached with pipefail on (or the script has none)."""
    on = initial_on
    in_heredoc = None
    seen = 0
    for line in script.splitlines():
        if in_heredoc is not None:
            if line.strip() == in_heredoc:
                in_heredoc = None
            continue
        tag = heredoc_tag(line)
        for seg in split_unquoted_semicolons(line):
            body = seg.strip()
            if not body or body.startswith("#"):
                continue
            if TEE.search(seg) and not body.startswith("#"):
                seen += 1
                if not on:
                    return False
            on = set_pipefail_state(seg, on)
        if tag:
            in_heredoc = tag
    return True if seen else True


def script_sets_pipefail_before_tee(script: str, initial_on: bool = False) -> bool:
    if not TEE.search(script):
        return False
    return script_tee_steps_have_pipefail(script, initial_on)


def is_bash_cmd(cmd: str) -> bool:
    return cmd.rsplit("/", 1)[-1] == "bash"


def shell_forces_pipefail(shell: str | None) -> bool:
    shell = (shell or "").strip()
    if shell == "bash":
        return True
    fields = shell.split()
    if not fields or not is_bash_cmd(fields[0]) or "{0}" not in shell:
        return False
    opts, _, _ = shell.partition("{0}")
    return script_sets_pipefail_before_tee("set " + opts + "\nplaceholder | tee /dev/null")


def run_fixtures() -> None:
    def expect(name: str, cond: bool) -> None:
        if not cond:
            raise SystemExit(f"FAIL: pipefail fixture {name}")

    expect(
        "set -euxo pipefail",
        script_sets_pipefail_before_tee("set -euxo pipefail\nfalse | tee x"),
    )
    expect(
        "set -euo pipefail",
        script_sets_pipefail_before_tee("set -euo pipefail\nfalse | tee x"),
    )
    expect(
        "set -eux is not enough",
        not script_sets_pipefail_before_tee("set -eux\nfalse | tee x"),
    )
    expect(
        "commented set",
        not script_sets_pipefail_before_tee("# set -euo pipefail\nfalse | tee x"),
    )
    expect(
        "set +o undoes",
        not script_sets_pipefail_before_tee(
            "set -euo pipefail\nset +o pipefail\nfalse | tee x"
        ),
    )
    expect(
        "indented set ignored",
        not script_sets_pipefail_before_tee("  set -euo pipefail\nfalse | tee x"),
    )
    expect("shell bash", shell_forces_pipefail("bash"))
    expect(
        "shell template before {0}",
        shell_forces_pipefail("/usr/bin/bash --noprofile --norc -e -o pipefail {0}"),
    )
    expect("glued -eo before {0}", shell_forces_pipefail("bash -eo pipefail {0}"))
    expect(
        "option after {0} is a script arg",
        not shell_forces_pipefail("bash {0} -o pipefail"),
    )
    expect("default empty shell", not shell_forces_pipefail(""))
    expect("bash -e {0}", not shell_forces_pipefail("bash -e {0}"))
    expect(
        "later tee after set +o",
        not script_sets_pipefail_before_tee(
            "set -euxo pipefail\ntrue | tee a\nset +o pipefail\nfalse | tee b"
        ),
    )
    expect(
        "indented disable counts",
        not script_sets_pipefail_before_tee(
            "set -euxo pipefail\nif true; then\n  set +o pipefail\nfi\nfalse | tee x"
        ),
    )
    expect(
        "same-line set before pipe",
        script_sets_pipefail_before_tee(
            "set -euxo pipefail; false | tee x"
        ),
    )
    expect(
        "heredoc set is not an enable",
        not script_sets_pipefail_before_tee(
            "cat >/tmp/x <<'EOF'\nset -euxo pipefail\nEOF\nfalse | tee x"
        ),
    )
    expect(
        "job shell on, then set +o before tee",
        not script_sets_pipefail_before_tee(
            "set +o pipefail\nfalse | tee x", initial_on=True
        ),
    )


def collect_block(lines: list[str], start: int, base_indent: int) -> tuple[str, int]:
    rest = lines[start].split(":", 1)[1].strip()
    if rest not in ("|", "|-", ">", ">-"):
        return rest.strip().strip("\"'"), start + 1
    body: list[str] = []
    i = start + 1
    while i < len(lines):
        if lines[i].strip() == "":
            body.append("")
            i += 1
            continue
        ind = len(lines[i]) - len(lines[i].lstrip(" "))
        if ind <= base_indent:
            break
        prefix = " " * (base_indent + 2)
        body.append(lines[i][len(prefix) :] if lines[i].startswith(prefix) else lines[i].lstrip())
        i += 1
    return "\n".join(body), i


def parse_jobs(lines: list[str]) -> tuple[str, list[dict]]:
    jobs: list[dict] = []
    wf_shell = ""
    job = None
    step = None
    pending_shell_owner = None
    jobs_at = next((n for n, line in enumerate(lines) if line.startswith("jobs:")), None)

    def flush_step() -> None:
        nonlocal step
        if job is not None and step is not None:
            job["steps"].append(step)
        step = None

    def flush_job() -> None:
        nonlocal job
        flush_step()
        if job is not None:
            jobs.append(job)
        job = None

    i = 0
    while i < len(lines):
        line = lines[i]
        if not line.strip() or line.lstrip().startswith("#"):
            i += 1
            continue
        indent = len(line) - len(line.lstrip(" "))
        key, _, rest = line.lstrip().partition(":")
        rest = rest.strip()

        if job is not None and indent <= 2 and key and not line.lstrip().startswith("-"):
            flush_job()

        if indent == 0 and key == "defaults":
            pending_shell_owner = "workflow"
            i += 1
            continue
        if indent == 0 and key == "jobs":
            pending_shell_owner = None
            i += 1
            continue
        if (
            indent == 2
            and key
            and not line.lstrip().startswith("-")
            and jobs_at is not None
            and i > jobs_at
        ):
            flush_job()
            job = {"name": key, "shell": "", "steps": []}
            pending_shell_owner = None
            i += 1
            continue
        if key == "defaults" and job is not None and indent == 4:
            pending_shell_owner = "job"
            i += 1
            continue
        if key == "run" and pending_shell_owner and indent in (2, 6):
            i += 1
            continue
        if key == "shell" and pending_shell_owner:
            shell = rest.strip().strip("\"'")
            if pending_shell_owner == "workflow":
                wf_shell = shell
            elif pending_shell_owner == "job" and job is not None:
                job["shell"] = shell
            i += 1
            continue
        if key == "steps" and job is not None:
            pending_shell_owner = None
            i += 1
            continue
        if job is not None and line.lstrip().startswith("- ") and indent == 6:
            flush_step()
            step = {"name": "", "shell": "", "run": ""}
            rest_of = line.lstrip()[2:]
            if rest_of.startswith("name:"):
                step["name"] = rest_of.split(":", 1)[1].strip().strip("\"'")
            elif rest_of.startswith("run:"):
                r = rest_of.split(":", 1)[1].strip()
                if r in ("|", "|-", ">", ">-"):
                    body, ni = collect_block(lines, i, indent)
                    step["run"] = body
                    i = ni
                    continue
                step["run"] = r.strip().strip("\"'")
            i += 1
            continue
        if step is not None and indent >= 8:
            if key == "name" and not step["name"]:
                step["name"] = rest.strip().strip("\"'")
            elif key == "shell":
                step["shell"] = rest.strip().strip("\"'")
            elif key == "run":
                if rest in ("|", "|-", ">", ">-"):
                    body, ni = collect_block(lines, i, indent)
                    step["run"] = body
                    i = ni
                    continue
                step["run"] = rest.strip().strip("\"'")
            i += 1
            continue
        i += 1
    flush_job()
    return wf_shell, jobs


def check_file(path: str) -> list[str]:
    lines = open(path, encoding="utf-8").read().splitlines()
    wf_shell, jobs = parse_jobs(lines)
    bad: list[str] = []
    seen = 0
    for job in jobs:
        for step in job["steps"]:
            if not TEE.search(step["run"] or ""):
                continue
            seen += 1
            sh = step["shell"] or job["shell"] or wf_shell
            ok = script_tee_steps_have_pipefail(
                step["run"], initial_on=shell_forces_pipefail(sh)
            )
            if not ok:
                label = f"{job['name']} / {step['name'] or '(unnamed)'}"
                bad.append(label)
    if seen == 0:
        raise SystemExit(f"FAIL: {path} scan found no | tee steps")
    return bad


def main() -> int:
    run_fixtures()
    if len(sys.argv) != 2:
        print("usage: check-release-tee-pipefail.py RELEASE_YML", file=sys.stderr)
        return 2
    path = sys.argv[1]
    bad = check_file(path)
    if bad:
        print(f"FAIL: | tee without pipefail in {path}:", file=sys.stderr)
        for item in bad:
            print(f"  {item}", file=sys.stderr)
        return 1
    print(f"PASS: all | tee steps in {path} run under pipefail")
    return 0


if __name__ == "__main__":
    sys.exit(main())
