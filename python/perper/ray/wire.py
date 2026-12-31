"""Calls between actors, with their errors as they were raised."""

from __future__ import annotations

import asyncio
import functools
import os
import traceback
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any

import ray
from ray import cloudpickle
from ray.exceptions import RayActorError

from perper.errors import PerperError


class RemoteTraceback(Exception):
    """Where an error of another process came from."""

    def __str__(self) -> str:
        return f"\n{self.args[0]}"


class RemoteError(PerperError, RuntimeError):
    """An error of another process that cannot be sent as it is."""


@dataclass(frozen=True)
class Failure:
    """An error and its causes, on their way to the caller."""

    errors: list[bytes]

    @classmethod
    def of(cls, error: BaseException) -> Failure:
        chain: list[BaseException] = []
        cause: BaseException | None = error
        while cause is not None and cause not in chain:
            chain.append(cause)
            cause = cause.__cause__
        if not isinstance(chain[-1], RemoteTraceback):
            text = "".join(traceback.format_exception(error))
            chain.append(RemoteTraceback(f"in the process {os.getpid()}:\n{text}"))
        return cls([_dumped(each) for each in chain])

    def error(self) -> BaseException:
        first, *causes = [cloudpickle.loads(content) for content in self.errors]
        last = first
        for cause in causes:
            last.__cause__ = cause
            last = cause
        return first


def _dumped(error: BaseException) -> bytes:
    try:
        content = cloudpickle.dumps(error)
        if type(cloudpickle.loads(content)) is type(error):
            return content
    except Exception:
        pass  # It takes other arguments than it keeps, or holds a resource.
    return cloudpickle.dumps(RemoteError(f"{type(error).__qualname__}: {error}"))


def answering(method: Callable[..., Awaitable[Any]]) -> Callable[..., Awaitable[Any]]:
    """A method of an actor that returns its errors. Ray would replace their
    types and drop their causes. Call it with :func:`ask`."""

    @functools.wraps(method)
    async def answer(self: Any, *args: Any) -> Any:
        try:
            return await method(self, *args)
        except Exception as error:
            return Failure.of(error)

    return answer


async def ask(answer: Any) -> Any:
    """The result of a call, or its error."""
    found = await answer
    if isinstance(found, Failure):
        raise found.error()
    return found


async def dismiss(actor: Any, timeout: float) -> bool:
    """Has an actor release what it holds and ends its process. Returns whether
    it did so in time."""
    try:
        async with asyncio.timeout(timeout):
            await ask(actor.close.remote())
        return True
    except (RayActorError, TimeoutError):
        return False
    finally:
        ray.kill(actor)
