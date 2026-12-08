#!/usr/bin/env python3
"""Make memory-arm variants of ORCA-bench task packages.

For each task hash and arm, copy tasks/<hash> to <out>/<hash>-<arm> and:
  - memory arms (--memory DIR): copy DIR into environment/memory, add
    `COPY memory /app/memory` to the Dockerfile, and insert the pointer section
    into instruction.md after the Telemetry Tools section;
  - text arms (--insert FILE): insert FILE's Markdown at the same place;
  - tool arms (--bin DIR, with --insert): copy DIR's executables to /usr/local/bin in the image;
    --extra-host NAME:TARGET adds an extra_hosts entry to the main service (e.g. kb.internal:host-gateway,
    so the agent's tools can reach a service on the VM host);
  - base arm (neither): unchanged apart from the name.
The task.toml name becomes orca-bench/<hash>-<arm>; metadata, tests and solution are untouched.
With --preinstall-tmux, the Dockerfile installs tmux and asciinema right after FROM, so the
layer is built once and shared, and terminus-2 skips its per-trial apt install (which fails
often when many environments start at once). The agent sees the same tools either way.

    python make_arm_tasks.py --tasks-dir tasks/orca-bench --ids ids.txt --arm c2s --memory memory/c2s --out tasks-arms
"""
import argparse
import json
import os
import shutil

POINTER = """## Reference Notes

Reference notes about this system, compiled from its source code, configuration and documentation, are in `/app/memory/`. They describe the system in general, not this incident. Start with `/app/memory/README.md`.

"""

TMUX_RUN = ("RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y "
            "--no-install-recommends tmux asciinema && rm -rf /var/lib/apt/lists/*\n")


def insert_section(instr, section):
    anchor = "## Instructions"
    i = instr.find(anchor)
    if i < 0:
        raise SystemExit("no '## Instructions' heading to insert before")
    return instr[:i] + section + instr[i:]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tasks-dir", required=True)
    ap.add_argument("--ids", required=True, help="file with one task hash per line")
    ap.add_argument("--arm", required=True)
    ap.add_argument("--memory")
    ap.add_argument("--insert")
    ap.add_argument("--out", required=True)
    ap.add_argument("--preinstall-tmux", action="store_true")
    ap.add_argument("--bin")
    ap.add_argument("--extra-host", action="append", default=[])
    # Claude Code as the agent (Harbor's claude-code): where --memory goes in the image (its memory_dir, seeded into
    # Claude Code's auto memory, instead of /app/memory with a pointer), and Claude Code's managed settings
    ap.add_argument("--memory-target", default="/app/memory")
    ap.add_argument("--claude-settings", help="JSON for /etc/claude-code/managed-settings.json in the image")
    a = ap.parse_args()
    ids = [l.strip() for l in open(a.ids) if l.strip()]
    # --insert with --memory: the arm's own section in place of the pointer
    pointer = POINTER if a.memory_target == "/app/memory" else ""   # Claude Code loads its own memory
    section = open(a.insert).read().rstrip() + "\n\n" if a.insert else (pointer if a.memory else "")
    for h in ids:
        dst = os.path.join(a.out, f"{h}-{a.arm}")
        if os.path.exists(dst):
            shutil.rmtree(dst)
        shutil.copytree(os.path.join(a.tasks_dir, h), dst)
        toml = os.path.join(dst, "task.toml")
        s = open(toml).read()
        old = f'name = "orca-bench/{h}"'
        if old not in s:
            raise SystemExit(f"{h}: task name line not found")
        open(toml, "w").write(s.replace(old, f'name = "orca-bench/{h}-{a.arm}"', 1))
        if section:
            p = os.path.join(dst, "instruction.md")
            instr = open(p).read()
            open(p, "w").write(insert_section(instr, section))
        if a.preinstall_tmux:
            df = os.path.join(dst, "environment", "Dockerfile")
            lines = open(df).read().splitlines(keepends=True)
            if not lines[0].startswith("FROM "):
                raise SystemExit(f"{h}: Dockerfile does not start with FROM")
            lines.insert(1, TMUX_RUN)
            open(df, "w").write("".join(lines))
        if a.memory:
            shutil.copytree(a.memory, os.path.join(dst, "environment", "memory"))
            for root, dirs, files in os.walk(os.path.join(dst, "environment", "memory")):
                for d in dirs:
                    os.chmod(os.path.join(root, d), 0o755)
                for f in files:
                    os.chmod(os.path.join(root, f), 0o644)
            with open(os.path.join(dst, "environment", "Dockerfile"), "a") as f:
                f.write(f"\nCOPY memory {a.memory_target}\n")
        if a.claude_settings:
            json.loads(a.claude_settings)
            with open(os.path.join(dst, "environment", "claude-managed-settings.json"), "w") as f:
                f.write(a.claude_settings)
            with open(os.path.join(dst, "environment", "Dockerfile"), "a") as f:
                f.write("\nCOPY claude-managed-settings.json /etc/claude-code/managed-settings.json\n")
        if a.bin:
            shutil.copytree(a.bin, os.path.join(dst, "environment", "arm-bin"))
            for f in os.listdir(os.path.join(dst, "environment", "arm-bin")):
                os.chmod(os.path.join(dst, "environment", "arm-bin", f), 0o755)
            with open(os.path.join(dst, "environment", "Dockerfile"), "a") as f:
                f.write("\nCOPY arm-bin/ /usr/local/bin/\n")
        if a.extra_host:
            dc = os.path.join(dst, "environment", "docker-compose.yaml")
            s = open(dc).read()
            if "\n  main:\n" not in s or "extra_hosts" in s:
                raise SystemExit(f"{h}: unexpected docker-compose.yaml")
            hosts = "".join(f'      - "{x}"\n' for x in a.extra_host)
            open(dc, "w").write(s.replace("\n  main:\n", "\n  main:\n    extra_hosts:\n" + hosts, 1))
    print(f"{len(ids)} task(s) -> {a.out} (arm {a.arm})")


if __name__ == "__main__":
    main()
