"""The cluster of the tests: of its own, small, and gone afterwards."""

import os
import shutil
import tempfile
from contextlib import contextmanager

import ray

from perper.ray import ActorResources, RayBackend, RayConfig

STORE = 256 * 1024 * 1024
#: Where the actors find the sources of the tests.
ENVIRONMENT = {"env_vars": {"PYTHONPATH": os.path.dirname(__file__)}}
#: Several workers have to fit on the two processors.
SMALL = ActorResources(num_cpus=0.25)


@contextmanager
def small_cluster():
    """Starts a cluster and returns its address. Never connects to one that runs."""
    # Not below the directory of pytest: the sockets need a short path.
    directory = tempfile.mkdtemp(prefix="perper-ray-", dir="/tmp")
    try:
        context = ray.init(
            address="local",
            num_cpus=2,
            object_store_memory=STORE,
            include_dashboard=False,
            _temp_dir=directory,
            runtime_env=ENVIRONMENT,
        )
        yield context.address_info["gcs_address"]
    finally:
        ray.shutdown()
        shutil.rmtree(directory)


def backend(live=None, **options):
    settings = {"worker": SMALL, "live": SMALL, "idle_timeout": 5.0, **options}
    return RayBackend(RayConfig(**settings), live)
