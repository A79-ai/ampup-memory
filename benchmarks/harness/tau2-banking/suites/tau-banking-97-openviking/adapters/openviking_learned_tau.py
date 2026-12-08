"""tau2-bench with OpenViking's search plus the experiences it learned from the practice runs, delivered as AmpUp's
advice is: retrieval config `openviking_learned` (the arm `openviking-learned`; evals/builds/openviking_learned_tau2_lme.py).

    python evals/adapters/drivers/tau2_cli.py --register <this file> run --retrieval-config openviking_learned ...

- **KB_search** is `openviking_or`'s exactly: the same pipeline spec, so the same collection named in code
  (`viking://resources/tau-banking-kb-or`, the 698 documents), the same top 10 and result format, and the same
  `info.retrieval_index`. No experience is in it.
- **The system prompt** is `openviking_or`'s with an "Advice for this kind of request" section after it, where the
  AmpUp arms put theirs (memstore_tau.py's `memstore_advice`): `$OPENVIKING_ADVICE_DIR/<task id>.md`, the experiences
  OpenViking ranked best for the task's opening in its own fold's account, rendered before the run and pinned by
  sha256. The adapter checks the folder against the arm's pin and passes each file's sha256 in
  OPENVIKING_ADVICE_SHA256S (JSON, file name -> sha256); a file that isn't the one pinned stops the run. The section's
  words are the AmpUp arms' but for their clause on procedures compiled from the documents, which OpenViking has none
  of.
"""
import hashlib
import json
import os
import pathlib
from typing import Dict

from tau2.domains.banking_knowledge import retrieval as R

PROMPT = pathlib.Path(__file__).with_name("classic_rag_openviking_advice.md")
ADVICE_MARK = "<<OPENVIKING_ADVICE>>"


def advice_for(task_id: str, folder: str = None, pins: Dict[str, str] = None) -> str:
    """The experiences pinned for a task: `<folder>/<task id>.md`, which must have the sha256 its pin names."""
    folder = folder or os.environ.get("OPENVIKING_ADVICE_DIR")
    pins = pins if pins is not None else json.loads(os.environ.get("OPENVIKING_ADVICE_SHA256S") or "{}")
    if not folder:
        raise RuntimeError("openviking_learned needs OPENVIKING_ADVICE_DIR, the arm's served experiences")
    name = f"{task_id}.md"
    path = pathlib.Path(folder) / name
    if not path.exists():
        raise RuntimeError(f"no served experiences for {task_id} in {folder}")
    data = path.read_bytes()
    if pins.get(name) != hashlib.sha256(data).hexdigest():
        raise RuntimeError(f"{path} isn't the file the arm pinned")
    return data.decode().strip()


def _prompt(template_path, knowledge_base, task=None) -> str:
    text = R.standard_prompt(template_path, knowledge_base, task)
    if task is None:
        # tau2 also builds an environment with no task, for the run's info block; every conversation's has its task
        return text.replace(ADVICE_MARK, "(Each conversation's own advice goes here.)")
    return text.replace(ADVICE_MARK, advice_for(task.id))


R.RETRIEVAL_VARIANTS["openviking_learned"] = R.RetrievalVariant(
    name="openviking_learned",
    prompt_template=PROMPT,
    build_prompt=_prompt,
    kb_search=R.RETRIEVAL_VARIANTS["openviking_or"].kb_search,   # openviking_or's search, its collection in code
    supports_top_k=True,
)

if __name__ == "__main__":
    from tau2.cli import main

    main()
