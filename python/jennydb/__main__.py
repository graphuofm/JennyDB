"""`python -m jennydb` is the `jennydb` command."""

from ._cli import main

# Only when run, not when imported (tools that inspect the package import every module).
if __name__ == "__main__":
    main()
