"""Infrastructure failures: telling them from wrong answers, and how long to wait before trying again.

A task run fails for infrastructure when its outcome says nothing about the arm:
- the model API refused or failed after the harness's own retries: OpenRouter's 402 (credits, or its in-flight
  budget), 429, 403 (a key's limit), a 5xx, a DNS or connection failure;
- the harness crashed, or ended without a graded outcome;
- its setup failed, or its VM was preempted.

The runner retries such a run (the benchmark's `retry: {on: infra, max_attempts}`), waiting between attempts what
OpenRouter's Retry-After or X-RateLimit-Reset says, else an exponential backoff. A 402 or 429 is the key's, not the
task's, so it also holds every worker of the shard for that long. A run that still fails is a failed row: its
metrics are null and `grader.verdict` says `infra failure`, so it is left out of every accuracy and comparison, and
the report counts it as failed. It is never graded as a wrong answer.
"""
import random
import re
import time

# kind -> what the error text says, most specific first. A model-API kind is the key's or the network's, never the arm's.
PATTERNS = [
    ("credits", r"in_flight_budget|exceed your available credits|verify (?:your )?(?:available )?credits|"
                r"insufficient credits|requires more credits|Payment Required|(?:code|status|error)\W{0,4}402\b"),
    ("rate_limit", r"RateLimitError|rate.?limit(?:ed)? exceeded|Too Many Requests|admission.control|"
                   r"(?:code|status|error)\W{0,4}429\b"),
    ("key_limit", r"Key limit exceeded|(?:code|status|error)\W{0,4}403\b"),
    ("auth", r"AuthenticationError|No auth credentials|Invalid API key|(?:code|status|error)\W{0,4}401\b"),
    ("connection", r"name resolution|Name or service not known|nodename nor servname|Cannot connect to host|"
                   r"Connection (?:refused|reset|aborted|error)|APIConnectionError|ConnectError|ConnectTimeout|"
                   r"ReadTimeout|RemoteProtocolError|Server disconnected|SSLError|timed out"),
    ("server", r"InternalServerError|ServiceUnavailable|BadGateway|Gateway Time-?out|Internal Server Error|"
               r"Service Unavailable|Bad Gateway|overloaded|(?:code|status|error)\W{0,4}5\d\d\b"),
    ("api", r"OpenrouterException|litellm\.\w*Error|openai\.\w*Error|\bAPIError\b"),
]
# Kinds that are the API key's state, shared by every task the key serves: one task's 402 or 429 holds them all.
KEY_LEVEL = {"credits", "rate_limit"}
# Failures of the harness rather than the model API (the adapters name these themselves).
HARNESS = {"harness", "no_verdict", "setup", "preempted"}
# What an agent's own run can end with: its budget, its context. These are graded outcomes, not failures.
AGENT_OUTCOMES = {"AgentTimeoutError", "ContextLengthExceededError", "OutputLengthExceededError"}

BASE_S, CAP_S = 30.0, 600.0     # backoff without a server's word: 30 s, 60 s, 120 s, ... at most 10 minutes


def kind(text):
    """The model-API failure an error text describes (a PATTERNS kind), else None."""
    for k, pat in PATTERNS:
        if re.search(pat, text or "", re.I):
            return k
    return None


def retry_after(text, now=None):
    """Seconds the server asked us to wait, from the error text it came in: a Retry-After header (OpenRouter puts its
    headers in the error body's metadata), or X-RateLimit-Reset (an epoch time, in ms or s). None when it said nothing."""
    text = text or ""
    m = re.search(r"retry[-_ ]after([-_ ]?ms)?\W{0,4}(\d+(?:\.\d+)?)", text, re.I)
    if m:
        v = float(m.group(2))
        return v / 1000 if m.group(1) else v
    m = re.search(r"x-ratelimit-reset\W{0,4}(\d{9,})", text, re.I)
    if m:
        v = float(m.group(1))
        v = v / 1000 if v > 1e12 else v
        return max(0.0, v - (time.time() if now is None else now))
    return None


def classify(text, now=None):
    """(kind, seconds to wait or None) for an error text; kind None when it isn't a model-API failure."""
    return kind(text), retry_after(text, now)


def backoff(attempt, wait=None, base=BASE_S, cap=CAP_S, rng=random.random):
    """Seconds before attempt `attempt + 1`: what the server asked (`wait`), capped, else base × 2^(attempt - 1), capped,
    each with up to 10% jitter so a shard's workers don't all come back at once."""
    s = min(max(0.0, wait), cap) if wait is not None else min(base * 2 ** max(0, attempt - 1), cap)
    return s + rng() * min(0.1 * s, 15.0)


def agent_failed(exception_type, message=""):
    """A model-API failure (kind) when a harness exception is one, else None. An agent's own outcome (out of time, out
    of context) is graded, not a failure."""
    if not exception_type or exception_type in AGENT_OUTCOMES:
        return None
    return kind(f"{exception_type}: {message or ''}") or "harness"


class Pause:
    """A hold shared by a shard's workers: after a 402 or 429 no new attempt starts until the key's wait is over."""

    def __init__(self, sleep=time.sleep, clock=time.time):
        self.until, self.sleep, self.clock = 0.0, sleep, clock

    def hold(self, seconds):
        self.until = max(self.until, self.clock() + seconds)

    def wait(self):
        while (left := self.until - self.clock()) > 0:
            self.sleep(min(left, 5.0))


def describe(kind_, attempts, message):
    return f"infra failure ({kind_ or 'harness'}) after {attempts} attempt{'s' * (attempts != 1)}: {message}"


def verdict(kind_, attempts, wait=None, **extra):
    """The `grader` of a failed row."""
    return {"verdict": "infra failure", "kind": kind_ or "harness", "attempts": attempts,
            **({"retry_after_s": round(wait, 1)} if wait is not None else {}), **extra}


def failed(row):
    """A row with no result: every metric null (an infra failure after retries, or a trial not graded yet)."""
    return all(v is None for v in (row.get("metrics") or {}).values())


def pending(row):
    """A row waiting for a judge that grades after the run (ORCA-bench's Codex judge)."""
    return bool((row.get("grader") or {}).get("pending"))
