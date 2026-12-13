import importlib.metadata

import jennydb


def test_native_module_loads():
    assert jennydb.FORMAT_VERSION == 1
    assert jennydb.__version__ == importlib.metadata.version("jennydb")
