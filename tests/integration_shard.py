"""Discover and run one stable partition of the integration test cases."""

from pathlib import Path
import sys
import unittest


def cases(suite):
    for entry in suite:
        if isinstance(entry, unittest.TestSuite):
            yield from cases(entry)
        else:
            yield entry


def main(index, count):
    root = Path(__file__).resolve().parent.parent
    sys.path.insert(0, str(root))
    loader = unittest.TestLoader()
    discovered = loader.discover(str(root / "tests"))
    if loader.errors:
        raise SystemExit("\n".join(loader.errors))
    ordered = sorted(cases(discovered), key=lambda case: case.id())
    shard = unittest.TestSuite(ordered[index - 1::count])
    return unittest.TextTestRunner(verbosity=2).run(shard).wasSuccessful()


if __name__ == "__main__":
    raise SystemExit(0 if main(*map(int, sys.argv[1:])) else 1)
