#!/usr/bin/env python3
"""Compares two recordings made by run.py.

    diff.py REFERENCE OURS           report differences, exit 1 when there are any
    diff.py --normalise RECORDING    print the recording without volatile values and prose

Ids, times, tokens and addresses become placeholders (the same id keeps the same placeholder within a recording, so
references are compared too). Sentences become "<text>": wording is ours, shape is not.
"""
import json, re, sys

ID = re.compile(r"(?<![A-Za-z0-9_-])(whpk_[A-Za-z0-9+/]{43}|h_[0-9a-f]{16}|f_[0-9a-f]+|[a-z]{1,8}_[A-Za-z0-9_-]{10,}|[0-9a-f]{12,64}|[A-Z0-9]{5}-[A-Z0-9]{5}|[A-Za-z0-9_-]{16,})(?![A-Za-z0-9_-])")
TIME = re.compile(r"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:\d\d)?")
ADDR = re.compile(r"https?://(127\.0\.0\.1|localhost)(:\d+)?")
TIME_KEYS = re.compile(r"(_at|^at|^ts|_until|_seconds|_age_s|^age_s|^waited_s|uptime.*)$")


class Normaliser:
    def __init__(self):
        self.ids = {}

    def id(self, m):
        # Field names and words can be long too, but have no digits or capitals.
        random = re.search(r"\d|[a-z][A-Z]|[A-Z][a-z]", m[0])
        return self.ids.setdefault(m[0], f"<id{len(self.ids) + 1}>") if random else m[0]

    def text(self, s):
        s = TIME.sub("<time>", ADDR.sub("<base>", s))
        s = ID.sub(self.id, s)
        return "<text>" if len(s.split()) > 3 else s

    def value(self, v, key=""):
        if isinstance(v, dict):
            return {ID.sub(self.id, k): self.value(x, k) for k, x in v.items()}
        if isinstance(v, list):
            return [self.value(x, key) for x in v]
        if key in ("version", "server_version", "docs_version", "ref") and re.fullmatch(r"v?\d+(\.\d+)+", str(v)):
            return "<version>"
        if isinstance(v, str):
            return self.text(v)
        if isinstance(v, float) or (isinstance(v, int) and not isinstance(v, bool) and TIME_KEYS.search(key)):
            return "<number>"
        return v


def load(path):
    norm = Normaliser()
    out = []
    for line in open(path, encoding="utf-8"):
        step = json.loads(line)
        out.append({"step": step["step"], "name": step["name"], "as": step["as"], "out": norm.value(step["out"])})
    return out


pairs = {}


def same(a, b):
    """Equal apart from placeholder numbers, which must correspond one to one across the whole recording."""
    if not (isinstance(a, str) and isinstance(b, str)):
        return a == b and type(a) is type(b)
    ids = re.compile(r"<id\d+>")
    if ids.sub("<id>", a) != ids.sub("<id>", b):
        return False
    return all(pairs.setdefault(x, y) == y for x, y in zip(ids.findall(a), ids.findall(b)))


def compare(a, b, path=""):
    if isinstance(a, dict) and isinstance(b, dict):
        for k in a:
            if k not in b:
                yield f"{path}.{k}: missing (reference {json.dumps(a[k])[:120]})"
            else:
                yield from compare(a[k], b[k], f"{path}.{k}")
        for k in b:
            if k not in a:
                yield f"{path}.{k}: extra ({json.dumps(b[k])[:120]})"
        if [k for k in a if k in b] != [k for k in b if k in a]:
            yield f"{path}: key order {list(b)} instead of {list(a)}"
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            yield f"{path}: {len(b)} items instead of {len(a)}"
        for i, (x, y) in enumerate(zip(a, b)):
            yield from compare(x, y, f"{path}[{i}]")
    elif not same(a, b):
        yield f"{path}: {json.dumps(b)[:160]} instead of {json.dumps(a)[:160]}"


if sys.argv[1] == "--normalise":
    for step in load(sys.argv[2]):
        print(json.dumps(step, ensure_ascii=False))
    sys.exit()

ref, ours = load(sys.argv[1]), load(sys.argv[2])
bad = 0
for a, b in zip(ref, ours):
    found = list(compare(a["out"], b["out"]))
    if found:
        bad += 1
        print(f"step {a['step']} {a['name']} as {a['as']}")
        for d in found:
            print("   ", d)
print(f"{len(ref) - bad} of {len(ref)} steps match" + ("" if len(ref) == len(ours) else f"; {len(ours)} answers recorded"))
sys.exit(1 if bad or len(ref) != len(ours) else 0)
