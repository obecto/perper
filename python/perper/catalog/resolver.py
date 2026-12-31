"""Names of datasets, and the datasets that are already stored."""

from __future__ import annotations

import importlib
import inspect
import os
from collections.abc import Iterable, Mapping
from dataclasses import dataclass, field
from typing import Any

from perper import _core
from perper._core import ParamValue, PublishConfig, Storage, StorageConfig
from perper.dataset.base import VirtualDataset, resolve_version
from perper.dataset.storage import open_storage
from perper.dataset.worker import (
    VirtualDatasetWorker,
    coerce_param,
    inspect_worker,
    param_types,
    resolve_params,
)
from perper.errors import (
    ConfigurationError,
    DefinitionConflictError,
    UnknownDatasetError,
)

#: Arguments of ``get_dataset`` and ``list_instances`` that are no parameters.
_RESERVED = frozenset({"name", "version", "storage", "publish_config"})


@dataclass(frozen=True)
class _Definition:
    """One name in one version."""

    name: str
    version: str
    target: type
    worker_type: type[VirtualDatasetWorker] | None
    params_schema: dict[str, type] | None
    defaults: dict[str, Any]
    metadata: dict[str, Any]
    is_default: bool

    def means_the_same(self, other: _Definition) -> bool:
        return (
            self.target is other.target
            and self.params_schema == other.params_schema
            and _same_params(self.defaults, other.defaults)
            and self.metadata == other.metadata
            and self.is_default == other.is_default
        )


@dataclass(frozen=True)
class _Alias:
    """Another name for a definition, with parameters of its own."""

    name: str
    target: str
    version: str | None
    defaults: dict[str, Any]
    metadata: dict[str, Any]

    def means_the_same(self, other: _Alias) -> bool:
        return (
            self.target == other.target
            and self.version == other.version
            and _same_params(self.defaults, other.defaults)
            and self.metadata == other.metadata
        )


def _same_params(one: dict[str, Any], other: dict[str, Any]) -> bool:
    # Typed, so that 1 and 1.0 and True stay different.
    return ParamValue(one) == ParamValue(other)


@dataclass
class _Names:
    """All registrations. Copied for a change of several at once."""

    definitions: dict[str, dict[str, _Definition]] = field(default_factory=dict)
    aliases: dict[str, _Alias] = field(default_factory=dict)

    def copy(self) -> _Names:
        definitions = {name: dict(known) for name, known in self.definitions.items()}
        return _Names(definitions, dict(self.aliases))

    def add(self, entry: _Definition | _Alias) -> None:
        name = entry.name
        if isinstance(entry, _Alias):
            if name in self.definitions:
                raise DefinitionConflictError(
                    f"'{name}' is a definition and cannot also be an alias"
                )
            known = self.aliases.setdefault(name, entry)
            if not known.means_the_same(entry):
                raise DefinitionConflictError(
                    f"the alias '{name}' was already registered with another meaning"
                )
            return
        if name in self.aliases:
            raise DefinitionConflictError(f"'{name}' is an alias and cannot also be a definition")
        versions = self.definitions.setdefault(name, {})
        known = versions.setdefault(entry.version, entry)
        if not known.means_the_same(entry):
            raise DefinitionConflictError(
                f"'{name}' version {entry.version} was already registered with another meaning"
            )
        if sum(version.is_default for version in versions.values()) > 1:
            raise DefinitionConflictError(f"'{name}' has two default versions")

    def check_aliases(self) -> None:
        for name in self.aliases:
            base, version, defaults = self.resolve(name)
            if version is not None and version not in self.definitions[base]:
                raise UnknownDatasetError(
                    f"the alias '{name}' names the version {version} of '{base}', "
                    "which is not registered"
                )
            for definition in self.definitions[base].values():
                if version in (None, definition.version):
                    _check_names(f"the alias '{name}'", definition, defaults)

    def resolve(self, name: str) -> tuple[str, str | None, dict[str, Any]]:
        """The definition behind a name, with the version and the parameters
        that the aliases on the way give."""
        path = [name]
        version: str | None = None
        defaults: dict[str, Any] = {}
        while (alias := self.aliases.get(path[-1])) is not None:
            version = version or alias.version
            defaults = {**alias.defaults, **defaults}
            if alias.target in path:
                raise DefinitionConflictError(
                    f"the aliases form a cycle: {' -> '.join([*path, alias.target])}"
                )
            path.append(alias.target)
        if path[-1] not in self.definitions:
            if len(path) == 1:
                raise UnknownDatasetError(
                    f"no dataset is registered as '{name}'; known names: "
                    f"{', '.join(sorted([*self.definitions, *self.aliases])) or 'none'}"
                )
            raise UnknownDatasetError(
                f"the alias '{path[-2]}' points to '{path[-1]}', which is not registered"
            )
        return path[-1], version, defaults

    def definition(self, name: str, version: str | None) -> _Definition:
        """The chosen version, or the only or the default one."""
        versions = self.definitions[name]
        if version is not None:
            if version not in versions:
                raise UnknownDatasetError(
                    f"'{name}' has no version {version}; known: {', '.join(versions)}"
                )
            return versions[version]
        if len(versions) == 1:
            return next(iter(versions.values()))
        for definition in versions.values():
            if definition.is_default:
                return definition
        raise ConfigurationError(
            f"'{name}' has several versions ({', '.join(sorted(versions))}) and no "
            "default one: name the version"
        )


def _check_names(where: str, definition: _Definition, params: Iterable[str]) -> None:
    known = {*(definition.params_schema or {}), *definition.defaults}
    unknown = set(params) - known
    if known and unknown:
        raise ConfigurationError(
            f"{where} gives the parameters {sorted(unknown)}, which '{definition.name}' "
            f"does not have; it has {sorted(known)}"
        )


class DatasetResolver:
    """Finds datasets by name.

    The registrations belong to this object and this process. What is stored is
    looked up in the catalog of the storage, which runs no code and needs no
    registration.
    """

    def __init__(self) -> None:
        self._names = _Names()

    # Registration

    def register(
        self,
        name: str,
        target: type[VirtualDatasetWorker] | type[VirtualDataset] | None = None,
        *,
        version: str | None = None,
        params_schema: Mapping[str, Any] | None = None,
        defaults: Mapping[str, Any] | None = None,
        alias_of: str | None = None,
        metadata: Mapping[str, Any] | None = None,
        is_default: bool = False,
    ) -> None:
        """Gives a name to a worker type or to a subclass of ``VirtualDataset``.

        ``params_schema`` and ``defaults`` add to those of the class. With
        ``alias_of`` instead of a target the name stands for another one that is
        already registered, and ``defaults`` are the parameters it fixes.
        ``is_default`` marks the version to use when none is named.

        Repeating a registration changes nothing. Another meaning for the same
        name and version is an error.
        """
        entry = _entry(
            name, target, version, params_schema, defaults, alias_of, metadata, is_default
        )
        self._add_all([entry])

    def load_catalog(self, yaml_path: str | os.PathLike[str]) -> list[str]:
        """Registers the definitions of a YAML file and returns their names.

        The file has a list ``datasets``. Its entries take the arguments of
        :meth:`register`, with the target as ``"package.module:Class"``. The
        order of the entries does not matter. After an error nothing of the file
        is registered. The named modules are imported, so load only files you
        trust.
        """
        import yaml

        with open(yaml_path, encoding="utf-8") as file:
            content = yaml.safe_load(file)
        entries = content.get("datasets") if isinstance(content, dict) else None
        if not isinstance(entries, list):
            raise ConfigurationError(f"{yaml_path} has no list 'datasets'")
        self._add_all([_entry_of_yaml(entry, yaml_path) for entry in entries])
        return [entry["name"] for entry in entries]

    def _add_all(self, entries: list[_Definition | _Alias]) -> None:
        names = self._names.copy()
        for entry in entries:
            names.add(entry)
        names.check_aliases()
        self._names = names

    # What is known here

    def is_registered(self, name: str) -> bool:
        """Whether the name is a definition or an alias."""
        return name in self._names.definitions or name in self._names.aliases

    def list_datasets(self) -> list[str]:
        """The names that can be asked for, with the aliases."""
        return sorted([*self._names.definitions, *self._names.aliases])

    def get_registered_datasets(self) -> dict[str, dict[str, Any]]:
        """The description of every name."""
        return {name: self._describe(name) for name in self.list_datasets()}

    def find_datasets(self, **filters: Any) -> list[dict[str, Any]]:
        """The descriptions whose ``metadata`` have the given values."""
        return [
            found
            for found in self.get_registered_datasets().values()
            if all(
                key in found["metadata"] and found["metadata"][key] == value
                for key, value in filters.items()
            )
        ]

    def get_metadata(self, name: str, *, version: str | None = None) -> dict[str, Any]:
        """How a dataset is asked for: its versions, parameters with types and
        defaults, columns, and whether it has history and live input.

        Runs no source and opens no storage. With several versions and no
        default one, the version has to be named.
        """
        base, pinned, _ = self._names.resolve(name)
        self._names.definition(base, version or pinned)  # Refuses a vague choice.
        return self._describe(name, version)

    def _describe(self, name: str, version: str | None = None) -> dict[str, Any]:
        base, pinned, fixed = self._names.resolve(name)
        versions = self._names.definitions[base]
        alias = self._names.aliases.get(name)
        common = {
            "name": name,
            "alias_of": None if alias is None else alias.target,
            "versions": sorted(versions),
        }
        version = version or pinned
        try:
            definition = self._names.definition(base, version)
        except ConfigurationError:
            return {**common, "version": None, "metadata": alias.metadata if alias else {}}
        defaults = {**definition.defaults, **fixed}
        types = definition.params_schema or {}
        params = {}
        for param in [*types, *(name for name in defaults if name not in types)]:
            kind = types.get(param)
            described = {"type": None if kind is None else kind.__name__.lower()}
            if param in defaults:
                described["default"] = defaults[param]
            params[param] = described
        worker_type = definition.worker_type
        traits = None if worker_type is None else inspect_worker(worker_type)
        return {
            **common,
            "version": definition.version,
            "params": params,
            "key": "key",
            "schema": None if worker_type is None else worker_type.schema,
            "supports_history": traits and traits.has_history,
            "supports_live": traits and traits.has_live,
            "metadata": {**definition.metadata, **(alias.metadata if alias else {})},
        }

    # Datasets

    def get_dataset(
        self,
        name: str,
        *,
        version: str | None = None,
        storage: Storage | StorageConfig | None = None,
        publish_config: PublishConfig | None = None,
        **params: Any,
    ) -> VirtualDataset:
        """The dataset of a name and parameters, whether it is stored or not.

        It is the same one as with ``VirtualDataset.create`` and the full
        parameters. The catalog is not read. The result can be awaited.
        """
        base, pinned, fixed = self._names.resolve(name)
        definition = self._names.definition(base, version or pinned)
        resolved = resolve_params(
            definition.params_schema, definition.defaults, {**fixed, **params}
        )
        return _create(definition, resolved, storage, publish_config)

    async def list_instances(
        self,
        name: str | None = None,
        *,
        version: str | None = None,
        storage: Storage | StorageConfig | None = None,
        **param_filters: Any,
    ) -> list[VirtualDataset]:
        """The stored datasets with the given name and parameters.

        Without a name the whole storage is searched. All versions are returned
        unless one is named. The parameters an alias fixes are filters too. A
        filter is compared in the type each dataset has stored, so ``1`` also
        finds ``1.0``, and a value that does not fit this type finds nothing. A
        result can be read at once. It can be filled when its code is registered
        here.
        """
        chosen = open_storage(storage)
        if name is not None and self.is_registered(name):
            name, pinned, fixed = self._names.resolve(name)
            version = version or pinned
            param_filters = {**fixed, **param_filters}
        param_filters = resolve_params(None, None, param_filters)
        found = await _core.Catalog(chosen).list_instances(name)
        return [
            self._client(chosen, descriptor)
            for descriptor in found
            if version in (None, descriptor.code_version)
            and _matches(descriptor.params, param_filters)
        ]

    def _client(self, storage: Storage, descriptor: _core.DatasetDescriptor) -> VirtualDataset:
        versions = self._names.definitions.get(descriptor.name, {})
        definition = versions.get(descriptor.code_version)
        if definition is not None:
            try:
                dataset = _create(definition, descriptor.params, storage, None)
            except ConfigurationError:
                # The stored parameters do not fit the code registered here.
                dataset = None
            if dataset is not None and dataset.stream_id == descriptor.stream:
                dataset._descriptor = descriptor
                return dataset
        return VirtualDataset._from_descriptor(storage, descriptor)


def _matches(stored: dict[str, Any], filters: dict[str, Any]) -> bool:
    if not filters.keys() <= stored.keys():
        return False
    typed = dict(filters)
    for name, value in filters.items():
        if type(stored[name]) in (int, float) and value is not None:
            try:
                typed[name] = coerce_param(name, value, type(stored[name]))
            except ConfigurationError:
                return False
    return _same_params(typed, {name: stored[name] for name in filters})


def _typed_defaults(types: Mapping[str, Any] | None, defaults: Mapping[str, Any]) -> dict[str, Any]:
    optional = {name: kind for name, kind in (types or {}).items() if name in defaults}
    return resolve_params(optional, defaults, {})


def _entry(
    name: str,
    target: Any,
    version: str | None,
    params_schema: Mapping[str, Any] | None,
    defaults: Mapping[str, Any] | None,
    alias_of: str | None,
    metadata: Mapping[str, Any] | None,
    is_default: bool,
) -> _Definition | _Alias:
    if not isinstance(name, str) or not name:
        raise ConfigurationError("a dataset needs a name")
    if alias_of is not None:
        if target is not None or params_schema is not None or is_default:
            raise ConfigurationError(
                f"the alias '{name}' takes only a version, defaults and metadata"
            )
        fixed = resolve_params(None, None, defaults)
        return _Alias(name, alias_of, version, fixed, dict(metadata or {}))
    is_client = isinstance(target, type) and issubclass(target, VirtualDataset)
    worker_type = target.worker_type if is_client else target
    if worker_type is not None or not is_client:
        inspect_worker(worker_type)
    types = param_types(getattr(worker_type, "params_schema", None))
    added = param_types(params_schema)
    types = None if types is None and added is None else {**(types or {}), **(added or {})}
    values = {**getattr(worker_type, "defaults", {}), **(defaults or {})}
    own = {*(getattr(worker_type, "params_schema", None) or {})}
    own |= {*getattr(worker_type, "defaults", {})}
    if own and (extra := {*(added or {}), *(defaults or {})} - own):
        raise ConfigurationError(
            f"'{name}' adds the parameters {sorted(extra)}, which "
            f"{worker_type.__name__} does not have; it has {sorted(own)}"
        )
    reserved = _RESERVED & {*(types or {}), *values}
    if reserved:
        raise ConfigurationError(
            f"'{name}' has parameters with reserved names: {', '.join(sorted(reserved))}"
        )
    declared = getattr(worker_type, "version", None)
    return _Definition(
        name=name,
        version=resolve_version(name, declared, version),
        target=target,
        worker_type=worker_type,
        params_schema=types,
        defaults=_typed_defaults(types, values),
        metadata=dict(metadata or {}),
        is_default=is_default,
    )


def _entry_of_yaml(entry: Any, path: Any) -> _Definition | _Alias:
    if not isinstance(entry, dict) or "name" not in entry:
        raise ConfigurationError(f"{path}: every dataset needs a 'name'")
    known = set(inspect.signature(DatasetResolver.register).parameters) - {"self"}
    if unknown := set(entry) - known:
        raise ConfigurationError(
            f"{path}: '{entry['name']}' has the unknown fields {sorted(unknown)}"
        )
    target = entry.get("target")
    return _entry(
        entry["name"],
        None if target is None else _import_target(entry["name"], target),
        entry.get("version"),
        entry.get("params_schema"),
        entry.get("defaults"),
        entry.get("alias_of"),
        entry.get("metadata"),
        entry.get("is_default", False),
    )


def _import_target(name: str, target: Any) -> Any:
    module, separator, attribute = str(target).partition(":")
    if not separator:
        raise ConfigurationError(
            f"the target of '{name}' must look like 'package.module:Class', not {target!r}"
        )
    try:
        found: Any = importlib.import_module(module)
        for part in attribute.split("."):
            found = getattr(found, part)
    except (ImportError, AttributeError) as error:
        raise ConfigurationError(f"the target of '{name}' cannot be loaded: {error}") from error
    return found


def _create(
    definition: _Definition,
    params: dict[str, Any],
    storage: Storage | StorageConfig | None,
    publish_config: PublishConfig | None,
) -> VirtualDataset:
    options: dict[str, Any] = {
        "id": definition.name,
        "params": params,
        "version": definition.version,
        "storage": storage,
        "publish_config": publish_config,
    }
    if definition.target is definition.worker_type:
        return VirtualDataset.create(worker_type=definition.worker_type, **options)
    client = definition.target
    accepted = inspect.signature(client).parameters
    if "params" not in accepted:
        # A constructor of its own takes the parameters by their names. It may
        # leave out those that the source fills in by itself.
        del options["params"]
        options = {name: value for name, value in options.items() if name in accepted}
        own = getattr(definition.worker_type, "defaults", {})
        own = _typed_defaults(definition.params_schema, own)
        for name, value in params.items():
            is_filled_in = name in own and _same_params({"": value}, {"": own[name]})
            if name in accepted or not is_filled_in:
                options[name] = value
    dataset = client.create(**options)
    if (dataset.id, dataset.version) != (definition.name, definition.version):
        raise DefinitionConflictError(
            f"{client.__name__} is registered as '{definition.name}' version "
            f"{definition.version}, but creates '{dataset.id}' version {dataset.version}"
        )
    return dataset


#: The registrations of this process.
resolver = DatasetResolver()
