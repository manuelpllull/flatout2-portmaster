#!/usr/bin/env python3
"""Catalog JSON without holding it whole in memory (for 1 GB handhelds).

A catalog is {"exe", "image_base", "code_start", "code_end", "functions": [...]} as json.dump writes it.
write_catalog() writes the same bytes as json.dump(doc) from one function at a time; iter_functions()
reads the functions back one at a time, and read_head() the four header fields. d3dx9_30.dll's full
catalog is about 200 MB of JSON, which json.load turns into several GB of Python objects.

  catalog_io.py same <a.json> <b.json>    exit 0 when both hold the same catalog (streamed comparison)
"""
import json, sys

_dec = json.JSONDecoder()
_CHUNK = 1 << 20


def write_catalog(path, head, functions):
    """head: dict of the header fields in order; functions: iterable of function dicts."""
    with open(path, "w") as fp:
        h = json.dumps(head)
        fp.write(h[:-1] + (', "functions": [' if head else '"functions": ['))
        first = True
        for d in functions:
            if not first:
                fp.write(", ")
            fp.write(json.dumps(d))
            first = False
        fp.write("]}")


def _stream(path):
    """(header dict, iterator over the function dicts) of a catalog file."""
    fp = open(path, "r")
    buf = fp.read(_CHUNK)
    key = '"functions": ['
    while key not in buf:
        more = fp.read(_CHUNK)
        if not more:
            raise ValueError(f"{path}: no functions list")
        buf += more
    i = buf.index(key)
    head = json.loads(buf[:i].rstrip().rstrip(",") + "}") if buf[:i].strip() != "{" else {}
    buf = buf[i + len(key):]

    def funcs():
        nonlocal buf
        try:
            pos = 0
            while True:
                while True:
                    j = pos
                    while j < len(buf) and buf[j] in " ,\r\n\t":
                        j += 1
                    if j < len(buf):
                        break
                    more = fp.read(_CHUNK)
                    if not more:
                        raise ValueError(f"{path}: truncated")
                    buf, pos = buf[pos:] + more, 0
                if buf[j] == "]":
                    return
                while True:
                    try:
                        obj, end = _dec.raw_decode(buf, j)
                        break
                    except json.JSONDecodeError:
                        more = fp.read(_CHUNK)
                        if not more:
                            raise
                        buf, j = buf[j:] + more, 0
                yield obj
                pos = end
                if pos > _CHUNK:
                    buf, pos = buf[pos:], 0
        finally:
            fp.close()
    return head, funcs()


def read_head(path):
    head, it = _stream(path)
    it.close()
    return head


def iter_functions(path):
    return _stream(path)[1]


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "same":
        ha, fa = _stream(sys.argv[2])
        hb, fb = _stream(sys.argv[3])
        n = 0
        if ha != hb:
            print("headers differ"); sys.exit(1)
        for a, b in zip(fa, fb):
            if a != b:
                print(f"function {n} differs: {a.get('address')} vs {b.get('address')}"); sys.exit(1)
            n += 1
        if next(fa, None) is not None or next(fb, None) is not None:
            print("lengths differ"); sys.exit(1)
        print(f"same catalog, {n} functions")
    else:
        print(__doc__); sys.exit(2)
