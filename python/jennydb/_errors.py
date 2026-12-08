"""The exceptions of the SDK (SPEC 7.4): one class per error code of SPEC section 10."""

from __future__ import annotations

from typing import Dict, Type


class Error(Exception):
    """Base class of every JennyDB error.

    ``code`` is one of the codes below, ``message`` says what happened and ``hint``
    says what to do next.
    """

    code: str = "INTERNAL"

    def __init__(self, message: str = "", hint: str = "") -> None:
        super().__init__(message, hint)
        self.message = message
        self.hint = hint

    def __str__(self) -> str:
        if self.hint:
            return f"{self.code}: {self.message} Hint: {self.hint}"
        return f"{self.code}: {self.message}"


def _class_name(code: str) -> str:
    return "".join(part.capitalize() for part in code.split("_"))


_CODES = (
    "NOT_INITIALIZED",
    "CONNECTION_FAILED",
    "SCHEMA_MISMATCH",
    "PERMISSION_DENIED",
    "REF_PROTECTED",
    "REF_NOT_FOUND",
    "REF_EXISTS",
    "REF_CONFLICT",
    "NODE_NOT_FOUND",
    "COMMIT_NOT_FOUND",
    "AMBIGUOUS_ID",
    "INVALID_ARGUMENT",
    "INVALID_ATTRS",
    "INVALID_PATH",
    "PAYLOAD_TOO_LARGE",
    "LEASE_HELD",
    "VERSION_MISMATCH",
    "GATE_REJECTED",
    "MERGE_FAILED",
    "CORRUPT_OBJECT",
    "INTERNAL",
)

BY_CODE: Dict[str, Type[Error]] = {}
for _code in _CODES:
    _name = _class_name(_code)
    _cls = type(
        _name,
        (Error,),
        {"code": _code, "__doc__": f"The error ``{_code}``.", "__module__": "jennydb"},
    )
    BY_CODE[_code] = _cls
    globals()[_name] = _cls
del _code, _name, _cls

__all__ = ["Error", "BY_CODE", "from_code"] + [_class_name(c) for c in _CODES]


def from_code(code: str, message: str, hint: str) -> Error:
    """The exception for an error code. Called by the native module."""
    cls = BY_CODE.get(code)
    if cls is None:
        error = Error(message, hint)
        error.code = code
        return error
    return cls(message, hint)
