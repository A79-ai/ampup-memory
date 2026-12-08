"""CRMArena-Pro (B2B) from its public releases, laid out as the advice scripts read it (their <eval dir>).

    python3 -m evals.adapters.crmarena.dataset fetch [<eval dir>]    # default $CRM_DS, else ~/data/crmarena

writes, each pinned to a commit and checked against the published row count:

- <eval dir>/tasks_b2b.json: the tasks (Hugging Face Salesforce/CRMArenaPro, config CRMArenaPro, split b2b: the
  dataset repo's tasks_b2b.json, 2,140 rows; `idx` is the task id every row and split file here uses);
- <eval dir>/crmarenapro_b2b_data.db: the B2B organization's records as SQLite (CRMArena's GitHub repo,
  local_data/crmarenapro_b2b_data.db), the database the SQL agent queries (advice_sql.py <db>, or CRM_DB).

Both are Salesforce AI Research's, under CC BY-NC 4.0: keep the attribution, and note the non-commercial term.

The published runs read an internal copy of the same eval directory (tasks_b2b.json, crmarena_b2b.db and a
train/test split.json). Its task ids and gold answers match the public b2b split on every row this harness scored;
that its database is byte-identical to crmarenapro_b2b_data.db was not checked, so `fetch` prints the sha256 of what
it wrote. split.json is not public: results/crmarena-pro/advice-haiku-held/raw/sets.json is the practice (660) and
held-out (330) ids advice_sets.py `held` cut from its train list, and advice_run.sh uses that file as it is.
"""
import hashlib
import json
import os
import sys
import urllib.request

HF_REPO, HF_REVISION = "Salesforce/CRMArenaPro", "8c055f5b45f15f7d996ee99277c4d0ea5049c6a8"
GH_REPO, GH_COMMIT = "SalesforceAIResearch/CRMArena", "521c1262162bb32f8f55b07193bb3931901e3587"
FILES = {
    "tasks_b2b.json": f"https://huggingface.co/datasets/{HF_REPO}/resolve/{HF_REVISION}/tasks_b2b.json",
    "crmarenapro_b2b_data.db": f"https://raw.githubusercontent.com/{GH_REPO}/{GH_COMMIT}/local_data/crmarenapro_b2b_data.db",
}
B2B_ROWS = 2140


def default_dir():
    return os.environ.get("CRM_DS") or os.path.expanduser("~/data/crmarena")


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def fetch(eval_dir=None):
    eval_dir = eval_dir or default_dir()
    os.makedirs(eval_dir, exist_ok=True)
    for name, url in FILES.items():
        p = os.path.join(eval_dir, name)
        if not os.path.exists(p):
            tmp = p + ".part"
            with urllib.request.urlopen(url, timeout=600) as r, open(tmp, "wb") as f:
                while chunk := r.read(1 << 20):
                    f.write(chunk)
            os.replace(tmp, p)
        print(f"{p}  sha256 {_sha(p)}")
    n = len(json.load(open(os.path.join(eval_dir, "tasks_b2b.json"))))
    if n != B2B_ROWS:
        raise SystemExit(f"tasks_b2b.json has {n} rows, not the b2b split's {B2B_ROWS}")
    print(f"CRM_DS={eval_dir}  CRM_DB={os.path.join(eval_dir, 'crmarenapro_b2b_data.db')}")


if __name__ == "__main__":
    if len(sys.argv) < 2 or sys.argv[1] != "fetch":
        raise SystemExit(__doc__)
    fetch(*sys.argv[2:3])
