"""Docker's address pools on an ORCA VM (evals/remote/setup-orca.sh runs this as root, before Docker's first use).

Docker's default pools hold 31 bridge networks: 172.17.0.0 to 172.31.0.0 as fifteen /16s, and 192.168.0.0/16 as
sixteen /20s. Every ORCA trial is a compose project with a network of its own, so 14 workers hold 14 at a time. A spot
VM started again after a preemption isn't set up again, and keeps the networks of the trials it was running; after
one or two restarts the pools ran out, and every new trial failed to set up ("all predefined address pools have been
fully subnetted": 87 runs on the two restarted VMs of results/orca-bench/2026-10-21-mini-orca-passages-split). The
same address space, cut into /24s, holds 4,096 networks. daemon.json's other settings are kept.

    python docker_pools.py /etc/docker/daemon.json   # prints "changed" when it rewrote the file (restart Docker)
"""
import json
import os
import sys

POOLS = [{"base": "172.17.0.0/16", "size": 24}, {"base": "172.18.0.0/15", "size": 24},
         {"base": "172.20.0.0/14", "size": 24}, {"base": "172.24.0.0/13", "size": 24},
         {"base": "192.168.0.0/16", "size": 24}]


def configure(path):
    """Set the pools in the daemon.json at `path`, keeping its other settings. True if the file changed."""
    try:
        with open(path) as f:
            text = f.read()
    except FileNotFoundError:
        text = ""
    cfg = json.loads(text) if text.strip() else {}
    if cfg.get("default-address-pools") == POOLS:
        return False
    cfg["default-address-pools"] = POOLS
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with open(path + ".new", "w") as f:
        json.dump(cfg, f, indent=1)
        f.write("\n")
    os.replace(path + ".new", path)
    return True


if __name__ == "__main__":
    if configure(sys.argv[1]):
        print("changed")
