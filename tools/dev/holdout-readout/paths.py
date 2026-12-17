"""Where the readout keeps its data: HOLDOUT_READOUT_DIR, else this folder (data/ and out/ are git-ignored here)."""
import os
ROOT = os.path.abspath(os.path.expanduser(os.environ.get('HOLDOUT_READOUT_DIR') or os.path.dirname(os.path.abspath(__file__))))
DATA = os.path.join(ROOT, 'data')
CONV = os.path.join(DATA, 'conv')
OUT = os.path.join(ROOT, 'out')
def data(*p): return os.path.join(DATA, *p)
