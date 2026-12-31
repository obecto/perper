"""Importing the package has no side effects."""

import importlib.util
import json

import pytest

from support import python


def test_import_starts_nothing(tmp_path):
    out = python(
        """
        import json, logging, os, sys, threading

        def log_settings():
            root = logging.getLogger()
            return root.level, list(root.handlers), logging.raiseExceptions, root.manager.disable

        # The standard asyncio module has loggers of its own.
        import asyncio
        before = log_settings()
        loggers = set(logging.Logger.manager.loggerDict)
        import perper, perper.backend, perper.catalog, perper.dataset, perper.errors, perper.stream
        print(json.dumps({
            "heavy": sorted({"ray", "pandas", "pyarrow", "numpy", "yaml"} & set(sys.modules)),
            "python_threads": threading.active_count(),
            "threads": len(os.listdir("/proc/self/task")),
            "logging_is_same": before == log_settings(),
            "new_loggers": sorted(set(logging.Logger.manager.loggerDict) - loggers),
            "files": os.listdir("."),
        }))
        """,
        cwd=tmp_path,
    )
    assert json.loads(out) == {
        "new_loggers": [],
        "heavy": [],
        "python_threads": 1,
        "threads": 1,
        "logging_is_same": True,
        "files": [],
    }


def test_ray_is_optional():
    """Without Ray everything else works, and the Ray backend says what it needs."""
    if importlib.util.find_spec("ray") is not None:
        pytest.skip("Ray is installed here")
    out = python(
        """
        try:
            import perper.ray
        except ImportError as error:
            print(error)
        """
    )
    assert "perper[ray]" in out


def test_a_definition_starts_nothing(tmp_path):
    out = python(
        """
        import os
        from perper import StorageConfig, VirtualDataset, VirtualStream, resolver
        from support import ListStream, Measurements
        threads = len(os.listdir("/proc/self/task"))
        storage = StorageConfig.local(".", cache_dir="cache")
        resolver.register("m", Measurements)
        resolver.get_dataset("m", storage=storage, device="A")
        ListStream([]).map(lambda key, value: value).cache("c", storage=storage)
        print(len(os.listdir("/proc/self/task")) - threads, os.listdir("."))
        """,
        cwd=tmp_path,
    )
    assert out.strip() == "0 []"
