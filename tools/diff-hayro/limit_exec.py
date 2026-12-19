"""Apply the requested address-space cap before replacing this child with diff-hayro."""

import os
import sys


def main(argv):
    try:
        import resource

        limit = int(argv[0]) * 1024 * 1024
        for inherited in resource.getrlimit(resource.RLIMIT_AS):
            if inherited != resource.RLIM_INFINITY:
                limit = min(limit, inherited)
        resource.setrlimit(resource.RLIMIT_AS, (limit, limit))
    except (ImportError, AttributeError, OSError, ValueError, OverflowError) as exc:
        print(f"cannot set RLIMIT_AS: {exc} (use --mem-limit-mib 0 to disable)", file=sys.stderr)
        return 1
    os.execv(argv[1], argv[1:])


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
