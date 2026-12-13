"""The `jennydb` command of the Python package.

`pip install jennydb` installs the same command line as the standalone binary,
including the MCP server: `jennydb mcp`, or without installing anything first,
`uvx jennydb mcp`. `python -m jennydb` works too.
"""

import signal
import sys

from . import _native  # type: ignore[attr-defined]  # the extension module has no stub


def main() -> None:
    # Python turns Ctrl-C into an exception that it can only raise between two of its
    # own instructions, and the command runs in native code. Give Ctrl-C its default
    # meaning back: it ends the process, as it does for the standalone binary.
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    sys.exit(_native._cli(["jennydb", *sys.argv[1:]]))
