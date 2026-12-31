"""Shared execution on Ray.

Import this package only where Ray is used. ``import perper`` never does::

    from perper.backend import use_backend
    from perper.ray import RayBackend, RayConfig

    use_backend(RayBackend(RayConfig(address="auto", max_workers=8)))

Every dataset then has one coordinator in the cluster, which all clients share.
"""

try:
    import ray as _  # noqa: F401
except ModuleNotFoundError as error:
    if error.name != "ray":
        raise
    raise ModuleNotFoundError(
        "perper.ray needs Ray: install the extra 'perper[ray]'", name="ray"
    ) from error

from perper.ray.backend import RayBackend
from perper.ray.config import ActorResources, RayConfig
from perper.ray.stream import ActorStream
from perper.ray.wire import RemoteError, RemoteTraceback

__all__ = [
    "ActorResources",
    "ActorStream",
    "RayBackend",
    "RayConfig",
    "RemoteError",
    "RemoteTraceback",
]
