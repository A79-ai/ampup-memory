"""Re-grade the expected-action checks in exported traces with arguments compared as values, not text.

Usage: python regrade_actions.py <traces dir or results.json>...

tau2-bench compares an expected action's arguments with the agent's as plain values, so a JSON-string
argument (call_discoverable_agent_tool's `arguments`) only matches when it is formatted the same way:
`{"user_id":"584f9c5d00"}` doesn't match `{"user_id": "584f9c5d00"}`. It also compares every argument the
*call* has, so a correct call with an extra optional argument fails, and `"x": null` in the task fails against
a call that leaves `x` out. adapters/tau2-bench-action-args-json.patch
fixes that in tau2-bench for new runs. This script applies the same rule to traces already exported:
it re-checks each expected action against the trace's tool calls, updates `action_match` and
`action_reward`, and for tasks graded on actions (`ACTION` in `reward_basis`) the ACTION component and
the reward. It rewrites the checks in a Markdown trace too if there is one, and prints any reward that
changes so the score file can be updated. Given a raw tau2-bench results.json, it re-grades every simulation in
place and keeps the file's formatting.
"""

import json
import re
import sys
from pathlib import Path


def canonical_arg(value):
    """The same rule as the patched tau2-bench: JSON-encoded objects or arrays compared as values, nulls dropped."""
    if isinstance(value, str):
        text = value.strip()
        if text[:1] in ("{", "["):
            try:
                return canonical_arg(json.loads(text))
            except ValueError:
                return value
        return value
    if isinstance(value, dict):
        # an explicit null and an omitted optional field mean the same thing
        return {k: canonical_arg(v) for k, v in value.items() if v is not None}
    if isinstance(value, list):
        return [canonical_arg(v) for v in value]
    return value


def matches(action, tool_call) -> bool:
    """tau2-bench's Action.compare_with_tool_call, with the patch."""
    if action["name"] != tool_call["name"]:
        return False
    args = tool_call.get("arguments") or {}
    args = json.loads(args) if isinstance(args, str) else args
    keys = action.get("compare_args")
    # with no compare_args, check the arguments the expected action specifies; extra ones on the call don't count
    keys = (action.get("arguments") or {}).keys() if keys is None else keys
    if len(keys) == 0:
        return True
    got = {k: v for k, v in args.items() if k in keys}
    want = {k: v for k, v in (action.get("arguments") or {}).items() if k in keys}
    return canonical_arg(got) == canonical_arg(want)


def check_line(ac) -> str:
    a = ac["action"]
    return f"- {'✅' if ac['action_match'] else '❌'} expected `{a['name']}` {json.dumps(a['arguments'])}"


def regrade_reward_info(ri, messages):
    """Re-check one simulation's expected actions; returns (checks changed, old reward, new reward)."""
    checks = ri.get("action_checks") or []
    # tau2-bench matches against every tool call in the conversation, the agent's and the customer's
    calls = [tc for m in messages if m["role"] in ("assistant", "user") for tc in (m.get("tool_calls") or [])]
    flipped = 0
    for ac in checks:
        ok = any(matches(ac["action"], tc) for tc in calls)
        flipped += ok != ac["action_match"]
        ac["action_match"], ac["action_reward"] = ok, 1.0 if ok else 0.0
    old_reward = ri["reward"]
    if "ACTION" in (ri.get("reward_basis") or []) and checks:
        action = 1.0 if all(ac["action_match"] for ac in checks) else 0.0
        breakdown = ri.get("reward_breakdown") or {}
        breakdown["ACTION"] = action
        ri["reward_breakdown"] = breakdown
        reward = 1.0
        for v in breakdown.values():
            reward *= v
        ri["reward"] = reward
    return flipped, old_reward, ri["reward"]


def regrade_results(path: Path):
    """Re-grade every simulation in a raw tau2-bench results.json, keeping the file's formatting."""
    raw = path.read_text()
    run = json.loads(raw)
    if "trimmed" in run:
        raise SystemExit(f"{path}: trimmed (trace_store.py); its messages are in {run['trimmed']['traces']}, regrade those")
    flips, changes = 0, []
    for sim in run["simulations"]:
        if not sim.get("reward_info"):
            continue
        flipped, old, new = regrade_reward_info(sim["reward_info"], sim["messages"])
        flips += flipped
        if old != new:
            changes.append((sim["task_id"], old, new))
    # write it back in whichever of the usual formats the file was in, so only the re-graded values change
    body = raw[:-1] if raw.endswith("\n") else raw
    original = json.loads(raw)
    formats = [dict(indent=i, ensure_ascii=a, separators=sep) for i in (None, 1, 2, 4) for a in (False, True)
               for sep in ((",", ":"), None)]
    fmt = next((f for f in formats if json.dumps(original, **f) == body), None)
    if fmt is None:
        raise SystemExit(f"{path}: unrecognized JSON formatting; not rewriting it")
    out = json.dumps(run, **fmt)
    path.write_text(out + ("\n" if raw.endswith("\n") else ""))
    return len(run["simulations"]), flips, changes


def regrade(path: Path):
    t = json.load(open(path))
    ri = t["reward_info"]
    checks = ri.get("action_checks") or []
    flipped, old_reward, _ = regrade_reward_info(ri, t["messages"])
    if flipped:
        t["regraded"] = "action checks re-graded with arguments compared as values: JSON parsed, nulls and extra call arguments ignored (regrade_actions.py)"
    path.write_text(json.dumps(t, indent=1))
    md = path.with_suffix(".md")
    if md.exists():
        lines = md.read_text().split("\n")
        idx = [i for i, ln in enumerate(lines) if re.match(r"- (✅|❌) expected `", ln)]
        if len(idx) == len(checks):
            for i, ac in zip(idx, checks):
                lines[i] = check_line(ac)
        lines[0] = re.sub(r"— reward \S+$", f"— reward {ri['reward']}", lines[0])
        md.write_text("\n".join(lines))
    return flipped, old_reward, ri["reward"]


def main():
    for d in sys.argv[1:]:
        if d.endswith(".json"):
            n, flips, changes = regrade_results(Path(d))
            for task_id, old, new in changes:
                print(f"  {task_id}: reward {old} -> {new}")
            print(f"{d}: {n} simulations, {flips} action checks changed")
            continue
        n = flips = 0
        for f in sorted(Path(d).glob("task_*.json")):
            flipped, old, new = regrade(f)
            n += 1
            flips += flipped
            if old != new:
                print(f"  {f.stem}: reward {old} -> {new}")
        print(f"{d}: {n} traces, {flips} action checks changed")


if __name__ == "__main__":
    main()
