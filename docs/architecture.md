# Perper architecture

Perper is a library for streams of records that are ordered by key. The author describes a stream
once. The same definition then runs in a notebook, on a Ray cluster or inside a Rust program, and
its results can be kept as durable history.

A client can look through the definitions, find the datasets that are already stored and check what
is missing, without starting any computation. A client that knows what it needs can ask for an
interval directly. Perper returns what is ready in order, lets the reader join work that has already
started, and finds the gaps that remain. By default, every continuous missing interval is assigned
as a whole. An author who knows how to divide it describes that in the same class. Durable history
becomes visible in finished subintervals. Every client keeps its own position and can continue with
live data.

This document is the contract of the library: what it promises, how the parts work together and how
that is checked. The code and the tests refer to its sections by number, so the numbers are stable.

It describes the library as designed, and not everything in it works yet. The README says what works
today, under [Limitations](../README.md#limitations) and [State of the
project](../README.md#state-of-the-project).

- [1. Architectural decisions](#1-architectural-decisions)
- [2. Public interface](#2-public-interface)
- [3. One definition, the same behavior](#3-one-definition-the-same-behavior)
- [4. How the graph runs](#4-how-the-graph-runs)
- [5. Durable history and recovery](#5-durable-history-and-recovery)
- [6. From history to live data](#6-from-history-to-live-data)
- [7. How the library is verified](#7-how-the-library-is-verified)

## 1. Architectural decisions

The following decisions have been made. The other sections define the technical contract and the
checks.

1. **Perper is an independent, general-purpose library.** The application supplies sources, schemas,
   functions and configuration. The library, its examples and its tests work in a clean environment.
2. **The core is written in Rust. Python is a full interface for writing and using streams.**
   Authors combine streams in both languages in one graph. One and the same Rust implementation can
   run locally from Python, in a Ray worker and directly in the process of a Rust application. How
   much of this Python can use today is in the [README](../README.md#limitations).
3. **Ray finds and starts the participants and distributes the work.** Perper decides which stream
   is wanted, which parts are missing, which work can be shared and what each subscriber receives.
4. **Delta Lake keeps the durable history, through delta-rs, in a local directory or on S3.**
   Clients see one logical dataset. The local file cache is transparent. Whether a result is stored
   is chosen for each stream.
5. **`VirtualDatasetActor` coordinates, `VirtualDatasetWorker` retrieves the data.** A shared
   dataset has one active coordinator. Perper creates separate instances of the worker to run at the
   same time. The author of the source implements the behavior of the worker. The common coordinator
   is internal to Perper.
6. **Intervals are decided on request, not in advance.** The author can override
   `split_range(from_key, to_key)` in their `VirtualDatasetWorker` or `VirtualStream`. By default,
   the method returns `[(from_key, to_key)]`. Perper checks the parts and decides which are ready to
   run in parallel.
7. **Readers share the work of filling gaps and read the history independently.** For a durable
   dataset, each reads what is published in Delta or a cached copy of it. Early delivery of live
   data is optional (§6.2).
8. **History and live input use one pair of settings for writing.** Every durable dataset has a
   target size of a Parquet file in bytes and a time for collecting data. When a retrieval ends
   normally, the finished remainder is submitted at once (§2.6).
9. **Compaction uses the same target size.** While the application runs the maintenance, Perper
   joins suitable small files with `OPTIMIZE`. `VACUUM` then frees the space of old files, once
   their retention time has passed and the versions that are still needed are protected (§5.5).
10. **The catalog helps to choose a stream.** `DatasetResolver` shows the definitions that are
    loaded in the application and can search the stored datasets in the chosen namespace. Coverage
    is checked in the Delta table itself. Work on a known stream can start without going through the
    catalog.

For clients, §2.1 describes reading, and §2.7 shows how to search the catalog and check for gaps.
For authors, §2.3–2.5 describe how streams are defined, and §2.6 says when results are published.
§4.3 follows a request to the workers. §5 covers writing, reading and maintaining the history and
the catalog. §6 describes how to continue with live data.

### 1.1. One stream in three environments

Take the sum of the last three measurements. The author writes the function and the update of the
window once, in Rust. For the keys `1, 2, 3, 4` and the values `2, 5, 4, 8`, the first two results
are invalid because there is not enough history. Then come `11` and `17`. A request for key 4 alone
also needs the measurements with keys 2 and 3, or an equivalent state.

| Where | How the same result is reached |
|---|---|
| Notebook | The Python client chooses the window, reads in batches and can add a Python function of its own after the sum. |
| Ray | If the author divides `[3, 4]` into `[3, 3]` and `[4, 4]`, the first worker reads 1–3 and the second 2–4. The inputs overlap. Each returns only its own sum. |
| Embedded in Rust | The program links the same Rust code at compile time, prepares the window at startup and feeds each measurement directly. It can use the result immediately. |

The definition, the ordering rules, the state transitions and the values are shared. Each separate
process has its own memory. To continue from the same place, it restores a compatible checkpoint or
replays the history that it needs. Sharing running work between clients is a service of distributed
execution. An embedded program can work entirely on its own.

### 1.2. What goes into each program

| Part | Responsibility and dependencies |
|---|---|
| Rust core | Definitions, identity, dependencies, intervals, ordering, state and progress rules. Local execution takes typed inputs from the program. |
| Python interface | Classes for streams and datasets, asynchronous enumeration, functions written in Python, and the connection to the Rust core through [PyO3](https://pyo3.rs). |
| Distributed execution | The Python adapter for Ray creates the named coordinator and the separate workers. The Rust core plans the intervals and checks the progress, whatever the language of the source. |
| Catalog | The application registers its names and definitions. To search for stored datasets and gaps, `DatasetResolver` uses the storage adapter. |
| Batch data and history | Conversion to Arrow and a separate Rust adapter for [delta-rs](https://github.com/delta-io/delta-rs), a file cache, local directories and S3. |

Dependencies point towards the core. A minimal Rust program compiles without Python, Ray, Arrow,
Delta or a network client. This is checked on the real dependency tree, with separate packages and
[optional Cargo dependencies](https://doc.rust-lang.org/cargo/reference/features.html). Importing
the library in Python starts no cluster, opens no storage and does not change global logging. A
local transformation works with the input it is given. A published version can be read through
delta-rs without a running producer. A shared computation uses the same Ray contract on one machine
or across several.

## 2. Public interface

The Python client interface keeps the names and the meaning of the reading operations of the earlier
version (§2.2). Rust uses the same concepts, with typed keys and values. Reading a source
asynchronously and feeding a record that is already there use one and the same definition. For
authors of particular datasets, the class that they inherit from to retrieve data changes (§2.4).
The client still names only the interval that it needs. The number of workers and the boundaries of
the tasks are not part of the request.

### 2.1. Stream, enumeration and dataset

- **`VirtualStream[K, V]`** describes how the pairs of key and value are obtained. It can come from
  a source or from other streams. Defining it neither enumerates nor copies the history.
- **An enumeration** starts with `enumerate_*`. The result is an `AsyncIterable`, which the client
  reads with `async for`. Every enumeration has its own position. Stopping one releases only its own
  interest.
- **`VirtualDataset`** is the client object for history and for filling intervals. For a durable
  dataset, `ensure_data(a, b)` succeeds when the whole interval is covered, including the parts that
  are proven to be empty and the declared gaps (§5.4). `dataset.to_stream()` returns a
  `VirtualDatasetStream`. An enumeration can itself trigger the filling and read the first published
  subinterval while the next one is still being computed. A client that first awaits `ensure_data`
  and then starts to enumerate chooses to wait for the whole interval.

| Operation | Behavior |
|---|---|
| `enumerate_range(a, b)` | Returns the records with `a ≤ key ≤ b` in order and ends. Both boundaries are included. With `a = b`, all records with that key are returned. |
| `enumerate_range_batched(a, b)` | Returns the same records in batches of type `pandas.DataFrame`. The boundaries between the batches do not change the result. |
| `enumerate_from(a)` | Starts at `a` inclusive, catches up with the history and continues live if the source supports that. |
| `enumerate_live()` | Receives the new records after the subscription has been registered. |
| `VirtualStream.map`, `reduce`, `offset` | Each returns a stream again. `map` processes a pair of key and value, `reduce` keeps the values that meet the condition, and `offset` shifts the boundaries of the request to the input. |
| `VirtualStream.in_actor(stream)` | Moves the execution to Ray through `ActorStream`. This call alone creates no durable table and promises no common result between independent clients. |
| `VirtualStream.to_dataset(stream, dataset_id)` | Returns a `VirtualStreamDataset`, which fills the requested parts and uses the division rule of the given stream (§2.5). |
| `VirtualStream.cache(stream, dataset_id)` | Combines `to_dataset` and `to_stream`. A repeated read uses the stored results. |

A request with two finite boundaries requires `from_key ≤ to_key`. With reversed boundaries, the
client gets an error before any coverage is looked up. When a valid request leaves no work after
shifting or after subtracting the coverage, `split_range` is not called.

The end of `enumerate_range` limits only the current enumeration. Another one can go further. In a
running enumeration, `StreamClient.consume_to(k)` reads up to and including `k` and holds back the
first record after it. `StreamCombiner.consume_to_and_get_last(k)` returns the updated values of the
inputs that have advanced. `combined_item` also keeps the previous values of the others. An input
appears in `combined_item` after its first value has been read. If a value from before the start of
the request is needed, the author includes the necessary lookback. When there is no new record, the
enumeration reaches `k` only with proven coverage, a following larger key in a stream that is
guaranteed to be ordered, or a confirmed end of the input.

When an enumeration is closed or canceled through a `cancellation_token`, Perper stops the requests
that belong to it and releases the buffers of the client. In a shared computation, the other clients
continue. An error in the source or in the function is passed on with the node, the partition and
the last safe position. It never turns into a normal end.

The same operations are used for bounded reading. The author of the particular stream decides
whether to choose a version by an additional field. This can be expressed with a filter or a derived
stream. An enumeration creates no copy, no new name and no durable dataset.

### 2.2. What changed from the earlier version, and why

Perper v2 replaces an earlier Python version. The table lists the problems of that version and what
they mean for this one.

| Problem in the earlier version | Requirement for v2 |
|---|---|
| `VirtualDatasetStream` could skip an unfilled interval if newer data was already there. | Reading advances only over proven coverage. `get_max_available_key` and `get_total_range` describe boundaries only. |
| `VirtualDatasetActor.ensure_data` went through the gaps one after the other. Every `_download_gap` called `self._retrieve_range` in the same actor. Concurrent requests could start the same work. | The actor reserves only the free parts before assigning them. Different instances of `VirtualDatasetWorker` process the independent parts (§4.3). |
| `VirtualDataset._create_actor` required a subclass, and `DatasetResolver` registered only dataset classes. | The base `VirtualDataset` can take a `worker_type` directly. The registry accepts that type too. A client class of one's own is optional. |
| `DatasetResolver` listed local registrations and their metadata. The objects that it created were cached only in the process. | `list_instances` also finds datasets that another process has stored. `VirtualDataset.find_gaps` checks for gaps without filling them (§2.7). |
| `DatasetStorageWriter` counted rows and used a timer. A `DataFrame` was written directly. | For single rows and for tables, the size of the resulting Parquet file is tracked. The same number of rows can give very different volumes (§2.6). |
| With `VirtualDataset.close`, a client could close the shared actor. | The client releases its own interest. Perper stops the workers and the coordinator according to the users and writes that remain (§4.5). |
| When switching to live data, a comparison by key alone dropped different records with the same key. The separate queues of the subscribers could grow without limit. | The enumeration of history keeps its own position in what is published (§5.4). Live and temporary streams use exact positions and a shared buffer with a limit (§6). |
| `cache` created a dataset before its asynchronous initialization. `StreamClient` imported `IVirtualStream`, which did not exist. | The first read initializes the dataset once and waits until it is ready. The helper classes work with the current `VirtualStream` and are checked from a clean installation. |
| `MapStream` applied the function row by row, even for batched reading. | `map` stays. There is an explicit batch transformation in addition, described in §2.3. |
| The old storage risked writing with a closed array after `flush`, and one value could be decoded differently by the two ways of reading. | The durable path of v2 uses Delta. Reading by rows and in batches must give the same values after publishing many times. |

With `offset` and integer shifts `p` and `q`, the request `[a, b]` reads `[a+p, b+q]` and keeps the
actual input keys, as the old enumeration by rows did. In batched reading, the key comes from the
column `key`. The index of the DataFrame has no part in the identity. With `enumerate_from`, only
the start is shifted; with `enumerate_live`, there is no boundary to shift. **The shift is applied
once, before the work is divided.** For `[0, 9]` and the shifts `+1, −1`, `[1, 8]` is read. If this
range is divided into `[1, 4]` and `[5, 8]`, both are read without another shift. Shifting `[0, 4]`
and `[5, 9]` separately would lose 4 and 5. Coverage is recorded for the input range that was
checked. With `cache` and `to_dataset`, the adapter looks for coverage by the converted boundaries
and reads the parts directly from the input of the `offset` that has already been applied. If no
interval is left after the shift, nothing is retrieved. Two separate client requests with `offset`
can mean something else than one common request.

### 2.3. How an author writes a stream

For a stream of one's own, one subclass of `VirtualStream` is enough. It holds the computation and,
if needed for filling history, the division rule (§2.5). An expression that is composed of existing
operations may need no class at all. A source with resources of its own can be described directly as
in §2.4.

- **In Python**, a source or a derived `VirtualStream` can still be defined with asynchronous
  methods, and existing streams can be combined with ordinary functions. Python runs the Python
  classes and functions. The author needs no Rust code, no compiler and no knowledge of Ray.
- **In Rust**, the author sets the types of the input and the output, the parameters and the
  computation. For a stream with state, they also describe the transitions of §3. The same
  implementation is linked into a Rust program and can be offered as a `VirtualStream` in Python.
  The common operations for reading, combining and storing keep working, without programming the
  function again.
- **When streams are combined**, every input states the expected schema and which stream supplies
  it. For a local Python function, objects of one's own are allowed too. When data crosses a
  boundary between languages, processes or storages, the concrete representation is checked. A
  missing conversion is reported before anything is assigned.

The new operation is **`VirtualStream.map_batches`**. It returns a `VirtualStream` and gives the
function a whole batch of consecutive records at once. The first variant takes and returns a
`DataFrame` with explicit keys. The order, the keys and the number of output records for the
requested part are kept. The function can thus work with arrays and columns. Operations that change
the frequency or combine different inputs can be described with the usual derived `VirtualStream`.
Changing the boundaries of the batch must not change the answer. A function for which the batch
itself has a meaning sets its logical groups explicitly, by key, window or input stream. The size of
the transport batch is a setting of the execution.

### 2.4. How an author provides a dataset

In the earlier version, a particular `VirtualDataset` created its own subclass of
`VirtualDatasetActor` in `_create_actor`. That subclass both served the clients and ran the code of
the source. In v2, the client keeps `create`, `initialize`, `ensure_data`, `to_stream` and `close`.
The client object connects the definition with the parameters and the storage. Checking the coverage
creates no actor. Initializing a worker opens the resources of one particular executor, and only
when there is work.

| Role | Who creates it, and how many instances there are | What it owns |
|---|---|---|
| `DatasetResolver` | The application loads the definitions. In Python, the object `resolver` stays available. | Local registrations, name resolution and access to the catalog of stored datasets. |
| `VirtualDataset` | Every client can create its own object for the same dataset. | The definition, the parameters, the connection to Perper and its own requests. |
| `VirtualDatasetStream` | `dataset.to_stream()` returns a stream. Every enumeration has a position of its own. | The reading order and the interest of the particular reader. |
| `VirtualDatasetActor` | Perper finds or creates one named Ray actor for the shared dataset in the agreed namespace (§3.1). | Requests for filling, reserved intervals, assignments, live subscriptions and the only right to publish to the table. |
| `VirtualDatasetWorker` | Perper creates instances according to the independent work. With complete history, there may be none. | Local connections, input readers and the computation state of the current work. |
| Storage adapter | Perper uses it in the workers, the coordinator and the readers. | In the worker, it encodes the data, tracks the file size and the time limit, and uploads the files. The coordinator publishes to Delta. The client reads the confirmed version. |

**In Python**, a new source needs only one subclass of `VirtualDatasetWorker`. The author describes
how the data is retrieved and, optionally, how the history is divided. The base `VirtualDataset`
takes the familiar `id`, the type `worker_type` and the parameters of the source through `create`.
The same dataset can be obtained by name through `DatasetResolver` (§3.1). A subclass of
`VirtualDataset` is useful for a constructor of one's own or additional client operations. Perper
provides `_create_actor` and the discovery of the Ray actor.

`worker_type` names an ordinary Python class that is available by name and version. Perper can plan
the work from its definition alone. Each executor then creates its own instance, with the identity
and the normalized parameters of the source. Open connections and the state of another process are
not passed on.

| Method of the instance | When Perper calls it |
|---|---|
| `_initialize()` | Once, when the instance is prepared. It opens the local resources. If it fails, no reading starts. |
| `_retrieve_range(from_key, to_key)` | Once per attempt at an assigned part of the history, with both boundary keys included. It asynchronously yields ordered pairs or batches. |
| `_retrieve_live(cancellation_event)` | For one active session of live input in a partition. It keeps yielding until it is stopped, ends or fails. |
| `_close()` | When the instance is released normally, also after a cancellation. It releases only its own resources. Correctness after a crash does not depend on it. |

So that the arguments of the methods can stay as they are, `self.context` provides the partition,
the fixed inputs, the starting position or state, the cancellation signal and a way to report how
far completeness is proven. The context is valid for one assignment. The author yields records and
evidence of progress. Perper connects them with the current attempt and manages the timer, the
files, the transactions and the subscribers. A source that has only history or only live data
declares that in advance. An unsupported operation returns a specific error.

**In Rust**, the registered type provides the same contract through a factory for separate instances
and through typed operations. Immutable settings and code are shared. Mutable resources belong to
the instance. In an embedded program, the inputs can be fed directly to the functions of §3.3,
without a Ray actor or an object that downloads history.

**With `cache` and `to_dataset`**, `VirtualStreamDataset` uses a ready-made worker of Perper. It
takes over from the old `VirtualStreamDatasetActor` the delegation to the original `VirtualStream`.
For every part, it reads the input stream without recursively turning to the cache that is being
filled. The division rule is chosen by the definition of the given stream (§2.5), before any
instance is created. The result of a function in a notebook can thus be stored too, without a worker
class of its own.

The state of an existing subclass of `VirtualDatasetActor` has to be reviewed before it is moved.
The functions that obtain data and the local resources move to the worker. If two methods rely on
one mutable collection in memory, that collection needs an explicit owner and an input from which it
can be rebuilt, or it stays in one sequential executor. Arbitrary commands to the old actor are not
copied to every worker. Compatibility with the client operations does not make such subclasses
compatible automatically.

### 2.5. What `split_range(from_key, to_key)` does

The method receives **one continuous free interval** of the history of one partition. It returns a
finite, ordered sequence of pairs with inclusive boundaries. Both base classes have an
implementation. **By default, the method returns `[(from_key, to_key)]`, whatever the length of the
interval.** The author does not announce the intervals in advance. There is no threshold for
automatic division. When the data is entirely ready or already assigned, there is nothing to divide.

| What the author writes | Where the method is | How Perper uses it |
|---|---|---|
| A source with `VirtualDatasetWorker` in Python | `split_range(cls, from_key, to_key)` as a [`@classmethod`](https://docs.python.org/3/library/functions.html#classmethod) of the same class | Called on the type, before executors are created. The retrieving methods run on the separate instances. |
| A `VirtualStream` of one's own in Python | `split_range(self, from_key, to_key)` on the definition of the stream | `to_dataset` uses this method through the ready-made adapter. `cache` takes the same path once. |
| A stream or a source in Rust | The same optional operation on the typed definition | The local and the distributed plan use one contract for the keys and the same default behavior. |

The parts run at the same time. If each part continues from what the previous one has published, as
for a model that is trained sequentially, the worker declares `is_sequential = True`. The parts then
run one by one from the lowest key, each after the previous one has been published. What is
published is read through `self.context.dataset`, at a fixed version. External objects that the rows
point to are stored through `self.context.artifacts` and handed in with
`report_progress(key, artifacts=[...])` right after the row. A missing or damaged object refuses the
publication.

The method is synchronous and uses only the boundaries and the immutable settings of the definition.
For a `VirtualStream`, the settings are available through the definition itself. If the method of a
worker needs them, the author adds `*, params` after `to_key`. On registration or direct creation,
Perper checks the arguments once and passes `params` by name only if it is declared. One class can
thus serve different datasets without shared mutable state.

Equal inputs give equal boundaries. The method opens no connections, reads no records and changes no
state. The current time, the free workers and the client have no part in the choice of the
boundaries.

**Example.** A client wants `[0, 999]`. `[0, 199]` and `[600, 799]` are ready, and another client
has already triggered `[200, 399]`. Two calls of `split_range` remain for the new work.

| Arguments | By default | If the author divides at every 100 integer keys |
|---|---|---|
| `(400, 599)` | `[(400, 599)]` | `[(400, 499), (500, 599)]` |
| `(800, 999)` | `[(800, 999)]` | `[(800, 899), (900, 999)]` |

One and the same client can thus give rise to two or four new parts. Each part can be passed on in
many batches. How many instances work at the same time depends on the state and the resources
(§4.4).

**Conditions for validity.** The first part starts at `from_key`, and the last one ends at `to_key`.
Each part contains keys and lies within this range. The parts are in order, without holes and
without overlap. Every admissible key belongs to exactly one part, even if there is no record with
it. For `[k, k]`, the only valid result is `[(k, k)]`. For `[0, 9]`, the pairs `(0, 4)` and `(4, 9)`
repeat 4, while `(0, 4)` and `(6, 9)` leave out 5. An empty list is an error too. Only a check of
the source can establish that an interval has no records (§5.1).

The rule applies to the **output keys of the particular node**. With `cache` and `to_dataset`, the
division comes from the given stream. Operations such as `map`, `reduce` and `map_batches` have the
default behavior and do not automatically inherit the boundaries of an earlier node. A window, for
example, sets its own output parts, and for each of them Perper also looks for the lookback. The
input dataset can divide its own gaps separately. In an ordinary local enumeration that assigns no
history, Perper does not call `split_range`.

### 2.6. When a durable result is published

A durable `VirtualDataset` has **two settings for publishing**. They apply both to `_retrieve_range`
and to `_retrieve_live`. Every assignment has a writer and a timer of its own. A short retrieval of
history can end while the live worker goes on collecting records.

| Setting | Meaning | Initial value |
|---|---|---|
| `target_file_size_bytes` | Target size in bytes of a single Parquet file, when writing and for `OPTIMIZE`. | 16 MiB (16,777,216 bytes) |
| `flush_interval` | Time in seconds during which the writer may collect more data. | 60 seconds |

These are the defaults. The application can change them for a particular dataset. The size is a
positive integer that the adapter supports for both operations. The time is a finite, non-negative
duration, fractions of a second included. With zero, every finished part is submitted at once. An
invalid setting is reported when the writing is configured.

The settings are given once per dataset, also with `to_dataset` and `cache`. The coordinator passes
them on with the assignment. A new reader does not change the writer. When the configuration
changes, the next assignments and the next maintenance cycle receive the new values. Tasks that have
started finish their work with the settings they received. The call `ensure_data(a, b)` and the
methods of the worker keep their arguments. There is no additional threshold by number of rows.

**Conditions for publishing**

1. **Size.** The estimate for a current Parquet file with data reaches the target. Every open file
   is tracked separately. Two files of 8 MiB, in different workers or in different physical
   partitions, do not trigger a threshold of 16 MiB.
2. **Time.** `flush_interval` has passed since the first waiting row or the first new proof of an
   empty interval. The monotonic clock of the worker is used. Later rows do not postpone the
   deadline. The timer also works while the input pauses.
3. **End.** The retrieval finishes successfully, or the live session ends normally. The writer
   submits the checked remainder at once, even if it is a single row.

At the first of these conditions, the writer submits the finished section as in §5.1. When the size
and the deadline are reached together, it submits once. If there is no proven boundary yet, it
remembers that the threshold was reached and acts at the first such boundary. The remainder keeps
its age. What has been submitted already starts no new timer. Without new work, there are no
periodic empty writes.

| Example with the initial values | Behavior |
|---|---|
| The estimate for the file reaches 16 MiB after 8 seconds | If completeness is proven, publishing starts immediately. |
| One minute after the first waiting row, three months of history with a volume of 2 MiB have been processed | The deadline passes after that minute of work, whatever the values of the keys. |
| The retrieval ends after half a second with 12 rows | The remainder is submitted at the end. A shorter client request that joined the same retrieval causes no additional publication. |
| One finished row and then silence | When the deadline passes, the row can be published on its own. The silence of the source does not prove completeness for the next interval. |
| No rows, but a section is proven to be empty | Neighboring compatible empty sections are joined. Only the new coverage is published, without an empty file of user rows. |
| The key is still open when the deadline passes | The proven boundary is awaited, without a second collecting period and without empty attempts to write. |

**When a reader sees the result.** The time for finishing the files, uploading, checking and the
transaction in Delta comes on top of the collecting time. With the initial settings and three
results that are stored one after the other, each can wait up to a minute for collecting. The
application can shorten the time for a dataset or leave an intermediate result temporary. For live
input, the time also affects how much has to be recovered when a machine is lost. Early delivery has
its own condition for visibility (§6.2).

`split_range` sets the tasks. The size and the time control the writing within each task. The
boundaries of `map_batches`, the transport batches and the batches of `enumerate_range_batched` are
chosen independently of the file size.

### 2.7. Catalog and checking what is available

One definition, `measurements`, takes a parameter `device`. Device A already has history, and nobody
has asked for data of device B yet. The name is registered once. The two new operations are
`list_instances`, which finds stored datasets, and `find_gaps`, which checks a chosen interval.

| Question | Operation | What it returns |
|---|---|---|
| What can I request by name? | `resolver.list_datasets()` or `resolver.find_datasets(**filters)` | The loaded names, or the definitions that match the filters on metadata. |
| How is a particular stream specified? | `resolver.get_metadata("measurements")` | Name, version, parameters with types and initial values, key, schema or the rule for it, support for history and live input. |
| What is already stored? | `await resolver.list_instances("measurements", device="A")` | A list of `VirtualDataset` for the published datasets that match the given parameters. |
| What is not covered? | `await dataset.find_gaps(0, 299)` | The uncovered intervals in the chosen version of this dataset. |
| What is not covered or is a declared gap? | `await dataset.find_incomplete(0, 299)` | The uncovered intervals and the declared gaps of the live input, in the same version (§5.4). |
| Which version should I fix? | `await dataset.latest_version()` or `await dataset.describe_version(17)` | `DatasetVersion`: stream, table, generation, version of the table, of the code and of the schema. |
| What was it computed from? | `await dataset.parts(0, 299, version=17)` | The whole published parts: interval, number of rows, checksum and the versions of the inputs by role. |

`list_instances()` without a name searches the whole accessible namespace (§5.6). Every result is a
client object with an identifier, a name, the version of the definition, the visible parameters and
the schema. `find_gaps`, `to_stream` and `ensure_data` can be called on it directly. For finished
history, a reader is enough. Filling also needs the code of the producer (§3.2). With a known name
and parameters, the client can use `get_dataset` directly, also for device B, which has no data.

With the confirmed history `[0, 99]` and `[200, 299]`, the check returns `[(100, 199)]`. After
partial filling, only the uncovered remainder is shown. Once the whole interval is covered, even if
it is empty or has a declared gap, the result is `[]`. The query does not reserve intervals for work
(§4.3).

Looking around reads only descriptors, the log and the necessary service records. It creates no
table, stores no protection of a version, does not start Ray, does not connect to the source and
triggers no filling. How to find out what else an external source can offer is up to the
application.

## 3. One definition, the same behavior

### 3.1. Identity of the stream and of the data

The author sets the name and the version of the function, the parameters, the inputs by role, the
schema, the key and the order. The source declares how it determines the range that can be
recovered, how it proves completeness and how it changes over to live reading. A derived function
describes the input intervals that a given output interval needs, the lookback, the initial state
and the condition for a finished result. The dependencies form an acyclic graph. A cycle is reported
with its path through the nodes before anything is assigned. State from a previous step belongs to
the function.

The order of the keys is part of the contract. `VirtualStream` keeps the generic type `K` and the
specialization `IntKeyVirtualStream`. For a durable dataset, a representation, a comparison and
boundaries that can be stored without loss are declared. For integers, adjacency is checked without
overflow, also at the largest key. For another type, dividing into inclusive intervals is allowed
only if the order of the keys makes it possible to prove adjacency. Without such a rule, the
interval stays whole. All records with the same key in a partition are in one part. Positions within
that group serve reading and recovery.

For keys without an immediate successor, a remainder such as `(b, c]` is possible after subtracting
what is ready up to and including `b`. Perper reserves exactly this remainder. As it has no
inclusive start, Perper does not hand it to `split_range`. It can read `[b, c]` once and exclude the
group `b` before it accepts the output. An open right end is handled in the same way. The boundary
of the physical reading does not widen the right to write.

The schema states the types, the units of measurement, the permitted missing values and the order of
the fields. Columnar processing uses [Arrow](https://arrow.apache.org/docs/format/Columnar.html).
Every durable schema is checked for how it corresponds to Delta and Parquet. An unsupported type
needs an explicit converter.

There are four independent kinds of identity.

| What is identified | How it is recognized |
|---|---|
| Logical stream | The namespace of the data, the name, the version of the code and the schema, the normalized parameters, the settings that have an effect and the identity of the inputs by role. |
| Particular computation | The stream, the partition, the output interval, the exact versions and sections of the inputs, the initial state. |
| Record | A stable identifier in the partition and a revision. Equal keys are allowed. The source sets a stable order between them. |
| Position of a reader | The enumeration itself remembers how far it has come in every partition, including which record exactly it has read when keys are equal. The names of the files and the number of the last publication do not replace the position. |

`dataset_id` remains the familiar name. `DatasetResolver.register` accepts both a type
`VirtualDatasetWorker` and a particular type `VirtualDataset`. For the first, `get_dataset` creates
the base dataset with the given `worker_type` and the normalized parameters. For the second, it uses
the `create` of that type. In both cases, and also on direct creation, one and the same definition
determines the identity. The name of the client class does not change it.

**Names and versions.** The name denotes a family. `get_dataset` uses the chosen version or the
default one. An ambiguous choice has to be made precise. An alias points to the main name
(`alias_of`) and can set initial values. Explicit parameters take precedence. In a search by alias,
its initial values serve as filters. Two names for one definition with the same final parameters
lead to one dataset. Registering the same description again has no effect. Different meanings of one
name and version, a cycle or a missing target of an alias are an error at registration.

For shared work, Perper ties the namespace of the data, the logical stream and the storage assigned
to it to one key for discovery. Two aliases of the same durable dataset lead to the same
coordinator. Two different definitions cannot claim one and the same table. This tie is checked for
every table, also when publishing. For a shared stream without durable storage, its identity in the
namespace of the data is enough. Separate clusters can read the same published data. The shared
active work is in the cluster and the Ray namespace that are assigned to the dataset.

A **part** is not the same as an **attempt**. The part has a stable identifier for the particular
computation and its output interval. Every attempt receives a separate number within the generation
of the coordinator. When the same part is assigned again, it keeps its identifier. When a remainder
is divided, parts are created for the new boundaries. The name of the worker has no part in the
identity of the result.

The parameters have a common typed representation in Rust and Python. It includes the default
values, the order of significant lists, the units and the rules for precision. The keys of a
dictionary are ordered unambiguously. The local address of an object and a hash of the language are
not a stable identity. Both languages use one Rust implementation to obtain the identifier.
Different functions are not merged because their names are similar or because they happen to give
the same result.

A change in the computation, in the schema or in a parameter that changes the result leads to
separate history, also for the derived streams that it affects. The version of `split_range` and the
chosen boundaries are recorded in the plan. A change only in how the work is divided keeps the
logical stream, as long as the results, the positions and the state at the common boundaries are the
same. When a value depends on the whole period, for example when it is normalized over that period,
the period is a parameter of the computation. Every subinterval uses the same basis for
normalization. Otherwise two overlapping requests could give different values for one and the same
key.

Adding a new record to an input continues the same logical stream. The machine, the client, the
publishing settings of §2.6, the size of the transport batch and the number of the last transaction
have no part in its name. A change of the target size keeps the coverage, even if the boundaries of
the files change. Two physical versions with the same input records in the section used can reuse a
result if the match is proven. When the moment of actual delivery is an input of a computation, it
is recorded explicitly as data.

A local function or an intermediate node in a notebook stays in its own graph. The author can share
the definition through the package of the application. A result of `to_dataset` or `cache` with a
name is visible in the shared storage after its first publication. Shared execution alone stores no
history.

To share between processes or to use a result again later, a reproducible version of the function,
its dependencies and all inputs that have an effect are needed. A variable from an interactive
session must be an explicit input if it affects the shared cache. If the execution depends on
randomness, the initial conditions are recorded, or the particular result is kept as a separate
version.

### 3.2. How the code to run is found

The description of the graph contains the version of the format, the identifiers of the functions,
the versions of the implementations, the parameters, the connections by role, the schemas, the
requirements on the inputs and the version of the state. A function declares whether it supports
history, live events, processing of batches and embedding. A computation that works only on a whole
finished interval is a valid stream for that use.

The application loads the definitions from its package with `register` or from an explicitly chosen
YAML file with `load_catalog`. `is_registered` and `get_registered_datasets` remain. Registrations
are local to the process. Listing in S3 loads no modules and runs no code from stored descriptors.

A client with a suitable reader for the schema can check the coverage and read the available history
even without a registered producer. Filling and live input require a compatible implementation of
the chosen version at the executor.

1. The author supplies a function or a worker type in Python, or a compiled Rust module. For Rust,
   the application links the same package into the embedded program and into the Python extension.
   Ready [binary packages for Python](https://pyo3.rs/main/building-and-distribution) for the target
   platforms are a goal. Until there are any, the extension is built from the source code.
2. When the execution is prepared, every environment connects the description with the
   implementation that it has locally. It checks the versions, the inputs, the types and the
   necessary abilities. For shared filling, the coordinator must be able to call the division rule
   of the same version of the definition. If something is missing, Perper names the path from the
   requested result to the incompatible node and the specific reason.
3. Different binary files from the same source code can share results only if they keep one and the
   same numeric contract. An option that changes the result is part of the version of the
   computation. Unknown compatibility means separate results. A manifest of the execution, with the
   exact packages, dependencies, build settings and the platform, is a goal. Perper does not write
   one yet, so the author changes the version when a build gives other results.

Workers exchange a description, input positions, data and, if needed, serialized state. Addresses of
functions, objects of the interpreter and the internal layout of Rust structures in memory are not
part of the format. One implementation can work in separate address spaces.

### 3.3. Events, time and state

The simplest function converts a value. For a more complex one, the author sets only the operations
that it needs. The following names describe their meaning and can be connected with existing code.

| Operation | Contract |
|---|---|
| `on_event` | Takes one event with a definite input and position, changes the state and yields zero or more ordered results. |
| `on_time` | The program supplies a logical moment. The function can give a result even without a new record. |
| `reset` | Handles an interruption explicitly, with its extent and reason. The definition says which state is lost and when the result is valid again. |
| `snapshot` and `restore` | Save and restore the state between two steps, including pending timers and partly finished groups. |
| `process_batch` | Optionally speeds up the processing of an ordered sequence. If single events are supported as well, the results and the final state match the execution step by step. |

The definition sets the order for equal keys, between the inputs and in relation to the timers. With
the rule “before `t`”, for example, all events with a time below `t` are processed first, then the
timer for `t`, and then the events with a time of exactly `t`. The program can move time forward
only with evidence of progress on the necessary inputs, or with a recorded decision about late
events. A replay supplies the same boundaries and decisions. The clock of the worker, reaching the
size or the deadline for writing and the end of a transport batch do not trigger `on_time` and do
not move logical time.

For the window of §1, the two previous observations are requested even when keys are sparse. They
take part only in the computation. The start of a stream without enough lookback, a section known to
be empty and lost records have different meanings. After an interruption that forces the window to
start anew, three new measurements are needed before there is a valid sum again.

For state that accumulates, a checkpoint ties together the version of the function and of the state
format, the parameters, the partition, the exact versions and positions of all inputs, logical time
and the last output that was produced. The updated state and the positions that belong to it are
captured at one and the same boundary. For recovery, a compatible checkpoint before the necessary
part is chosen, and the remainder is replayed. Without one, the computation starts from a known
beginning. If the inputs are already gone, the reader learns which part cannot be recovered.

State belongs to a particular computation and partition. It does not silently pass on from a
previous task of the same worker. Subscribers read the results independently. Two consecutive
sections can be computed in parallel only with initial states that can be recovered independently,
or with a combining operation that the author has proven to be equivalent. This also holds for two
separate gaps. Finished output records between them may not be enough for recovery. The later
computation then waits for the previous state or replays it from checked inputs.

For a stream that also works live, single records, arbitrary batches and the whole interval must
give results in the same order for the same inputs. Adding future records does not change a result
that has already been obtained, as long as the previous inputs are unchanged. A function that needs
later records declares that, and its output is finished only after them, or is available only for
finished history.

## 4. How the graph runs

### 4.1. Preparation and choice of boundaries

Perper checks the graph from the requested outputs to the inputs, for cycles, compatible schemas and
suitable execution. It merges equal nodes and fixes the applicable versions. For each dataset, it
first converts the boundaries of the client by the operation, `offset` included (§2.2). It then
finds the free intervals and applies §2.5. For every resulting output part, it determines the
necessary inputs, the lookback and the initial state. Requests to one and the same input are shared
by the same rules.

For the sum of §1.1, the two outputs together need the input `[1, 4]`. Measurements 2 and 3 can be
read once and used for both sums. The stored value for key 3 does not itself contain the window that
key 4 needs. That is why dividing the output and preparing the input are checked separately.

A local enumeration of given data can call the function or the worker in the same process. A shared
computation uses the registered definition and the common key of §3.1. Storing history adds the
protocol of §5. If Ray runs on one machine, the responsibilities in publishing stay the same. Local
execution alone gives no separate right to publish to a shared table.

A program can choose a part of a graph that is already described and supply its inputs locally. When
moving from a notebook to embedding, the identifiers, connections, settings and schemas of the
chosen nodes are kept. For the sum of §1.1, for example, the archive reader is replaced by
measurements that the program feeds in. The compatibility of the input is checked. Two different
sources are not assumed to have the same content just because their schema is the same.

Neighboring Rust functions in one module can be called directly in one process. A common dependency
is computed once for the compatible outputs. The plan keeps the necessary branches, explicit
`cache`, stored positions and the boundaries of recovery. A node with two consumers can pass its
result locally to one and send it in a batch to the other. One function in the graph does not need a
process of its own.

### 4.2. Python and Ray

[The protocol of
Ray](https://github.com/ray-project/ray/blob/0e93166c7f51b30e99e127020d7b37114397abf7/src/ray/protobuf/common.proto#L26-L30) describes
workers in Python, Java and C++. Perper uses Python workers, which call the compiled Rust module
through PyO3. The local Python application and the worker thus load the same interface. The versions
are set through the [environment of the
worker](https://docs.ray.io/en/latest/core/handling-dependencies.html) or an image that is prepared
in advance. The worker confirms the implementations that it has before it receives data.

An example of a mixed graph is **a Python source → two consecutive Rust nodes → an analysis in
Python**. The worker can hand a whole batch to Rust, run both nodes there and return a batch for the
analysis. In a computation with state, the worker keeps the same object between the batches. A long
operation purely in Rust [detaches from the interpreter](https://pyo3.rs/main/parallelism). Calling
Python code requires going back to the interpreter. Waiting for the work does not block the event
loop of the client. Cancellation is also checked between limited pieces of a long task.

- **Within Rust**, typed values, buffers borrowed for the duration of the call or arrays owned by
  the executor are enough. Modules that are compiled separately use an agreed format.
- **Between Rust and Python in one process**, compatible columns can be passed through [Arrow C
  Data](https://arrow.apache.org/docs/format/CDataInterface.html) and
  [PyCapsule](https://arrow.apache.org/docs/format/CDataInterface/PyCapsuleInterface.html). The
  owner keeps the memory until the last receiver releases it. A change of the layout, of how missing
  values are represented or a conversion to pandas may need a copy.
- **Between processes**, temporary streams pass batches with an explicit schema through Ray. For
  durable history, the dependent node reads the checked publication as in §5.4. Early live delivery
  on explicit request is described in §6.2. Between machines, serialization, transfer and buffers
  have to be taken into account. A suitable [amount of
  work](https://docs.ray.io/en/latest/core/patterns/too-fine-grained-tasks.html) is assigned,
  usually an interval or a partition. Single events are processed inside the worker.

Every boundary keeps the keys, the positions, the order, the precision, the types and the validity.
`null` and the valid floating-point number `NaN`, for example, are different if the schema tells
them apart. The metadata for the positions can be passed separately from the columns for the user.

### 4.3. How one request becomes parallel work

**Two clients see one and the same gap.** In the example of §2.7, both get `[(100, 199)]` from
`find_gaps`. A calls `ensure_data(0, 299)`, and B starts an enumeration that fills. The common
`VirtualDatasetActor` reserves `[100, 199]` for the first request before it waits for planning or
for a worker. The second request joins. With the default division and without a crash, there is
**one call of `_retrieve_range(100, 199)`**. With an explicit division, every independent output
part is assigned once.

On confirmation, the coordinator replaces the reservation of the published section with coverage in
one indivisible step. A late request with an old list of gaps gets what is ready and shares the work
for the remainder. After a crash, a computation may be repeated. Only one visible result is allowed
for one and the same logical part and revision (§5.2).

**An example with three readers.** `[0, 199]` is ready. Here the author has explicitly chosen to
divide at every 100 integer keys, and the parts can be computed independently.

| Who wants what | What it shares | What the coordinator calls `split_range` for |
|---|---|---|
| A wants `[0, 399]` | Reads `[0, 199]`. | For `[200, 399]` it gets `[200, 299]` and `[300, 399]`. |
| B wants `[100, 499]` while A is waiting | Reads `[100, 199]` and joins the work for `[200, 399]`. | Only for `[400, 499]`, where it gets one part. |
| C wants `[400, 499]` | Joins the last part or reads it when it is ready. | No new call. |

With the default method, A would give rise to one part `[200, 399]`, and B again only to
`[400, 499]`. In both cases, if the last part is published first, C can read it at once. B waits for
the records before it. When A stops, the work that B needs is not canceled. If only `[200, 249]` has
been published in the meantime, A and B can already continue up to there. Each keeps track of how
far it has read.

**Order of the actions for a shared dataset**

1. **Discovery.** With a known definition and parameters, the client finds the table by the identity
   of §3.1, without listing the datasets. If the finished history is enough, it can read it
   directly. When filling or shared execution is needed, Perper finds or creates the [named
   `VirtualDatasetActor`](https://docs.ray.io/en/latest/core/actors/named-actors.html) with
   `get_if_exists=True` and `lifetime="detached"`. After finding it, Perper checks the full identity
   of §3.1. The coordinator stays available when the client that first asked for it has ended. Its
   existence alone does not mean that a worker is reading live data (§6.1).
2. **Sharing and reserving.** On first access or after a restart, the coordinator first recovers the
   confirmed state. Requests wait for this common preparation. After every asynchronous read, the
   version is compared. A late answer does not undo newer coverage or a current reservation. Within
   one partition, the coordinator subtracts what is covered, connects the request with work that is
   already reserved, and reserves every maximal continuous free remainder, one after the other.
   There is no asynchronous wait between these actions. Incompatible input versions or initial
   states mean different computations (§3.1). A repeated request with the same identifier adds no
   interest.
3. **Division.** For every new remainder with inclusive boundaries, the coordinator calls
   `split_range` once for this plan. The core checks the whole answer by §2.5 and §3.1 before the
   first assignment for this gap. An error in the method or invalid boundaries release the
   reservation for this remainder. All readers affected receive the reason and the boundaries. On
   success, the parts replace the original reservation in one step. Each keeps the interest of the
   requests that cross it. The resulting parts are not handed to `split_range` again.
4. **Assignment.** The actor determines which parts can start (§4.4). It gives a free instance the
   output boundaries, the necessary input positions and versions, the initial state, the settings
   for writing, the generation and the number of the attempt. The lookback on the input can overlap.
   For compatible computations, output parts that are assigned at the same time do not overlap.
   Receiving the same assignment again within one attempt does not start a second retrieval.
5. **Retrieval.** In the process of the worker, Perper calls `_retrieve_range(a, b)` for the output
   part. The worker reads the necessary inputs and the lookback and yields only the output that
   belongs to the part. The conversion for `offset` has already been applied. The adapter checks the
   order and the schema.
6. **Publishing along the way.** For a durable dataset, the writer in the worker tracks the size of
   every file and the deadline as in §2.6. After the upload, it sends the coordinator, for each
   finished subinterval, the descriptions of the files with their actual sizes, the exact positions,
   the number of records, the proof of completeness and, if needed, the new state. The coordinator
   checks the attempt and publishes as in §5. The worker can go on with the next records of the same
   call. For a temporary stream, the finished batches are offered through the common buffer (§6.3).
7. **Reading and finishing.** Every reader of durable history continues up to the first gap that
   remains. `ensure_data` finishes after the coverage of the whole requested range has been checked.
   An error for an uncovered remainder reaches the requests affected, with the exact boundaries.
   Every client knows its own last safe position.

The coordinator carries out the short decisions about intervals, accepting results and rights to
publish one after the other. Longer preparation of the boundaries, waiting for workers and access to
the storage leave the actor free to take requests. After every wait, it checks the versions, the
reservations and the attempts. A plan that has been dropped cannot create tasks. When the coverage
has changed, only the remaining free intervals are planned. This is necessary because an
[asynchronous Ray actor](https://docs.ray.io/en/latest/core/actors/async-api.html) can interleave
the requests. Correctness does not depend on the [order in which they are
delivered](https://docs.ray.io/en/latest/core/actors/task-orders.html).

### 4.4. How workers are chosen

The coordinator starts separate Ray actors for the executors. Each creates its own instance of
`VirtualDatasetWorker`. These actors are [owned by the
coordinator](https://docs.ray.io/en/latest/core/fault-tolerance/actors.html) and can be released
together with it. Each serves one assignment at a time. Two simultaneous calls of `_retrieve_range`
for independent parts use two instances, on one machine or on different ones. The instance for live
reading is separate.

- **Independence.** `split_range` sets boundaries. To run in parallel, every part must have access
  to the necessary inputs and to the initial state of §3.3. With a dependency, the next part waits
  for the previous one. When a computation needs the whole range at once, the author leaves the
  interval whole and declares the full input that it needs. Even with the default method,
  independent gaps, partitions and branches can run in parallel.
- **Capacity.** The number of active workers depends on the independent parts that are ready, the
  use of processor and memory, the abilities of the source and the free space for unpublished data.
  The [resources are requested from
  Ray](https://docs.ray.io/en/latest/core/scheduling/resources.html), and the [pending
  work](https://docs.ray.io/en/latest/core/patterns/limit-pending-tasks.html) is limited. Twelve
  independent parts, for example, can be done by three workers in several rounds.
- **Dependencies.** Before it takes a worker for a dependent node, Perper makes sure that the
  necessary inputs are there or can make progress. A computation that waits does not hold the only
  resource that its own input needs. A requirement that cannot be met is reported with the node and
  the missing resource.
- **Reuse.** A free instance with a compatible configuration can take the next task, once the
  previous results are separated and the state of the attempt is released. A connection to a source
  can stay open. Carrying over computation state requires checked continuity. If an instance cannot
  be reused safely, a new one is created.
- **Live input.** A partition has one assignment of `_retrieve_live` in force. It has an instance of
  its own and the capacity that continuous work needs. The workers for history can catch up in
  parallel. If a source allows only one connection or only sequential reading, the plan respects
  that. Live input holds its resources as long as there are subscribers. Before it starts, Perper
  therefore checks whether the coordinator, all actors for live input and one worker for history fit
  on the nodes of the cluster together. If they do not, the subscription ends with an error before
  `start_timeout`. A dataset without history needs no room for a worker. A node that is still being
  added automatically must join within the same time.
- **Time limit for starting.** A coordinator, live input or an only worker whose resources are taken
  by others ends with a clear error after `start_timeout`. A worker that has others of the same
  dataset already working beside it waits until one of them ends.

### 4.5. Cancellation, loss of a worker and stopping

Reading history that is already published needs no active subscription at the coordinator. As long
as there are gaps, the request for filling keeps up the interest in the necessary intervals. For a
live or temporary stream, the interest lasts as long as the subscription. On `close`, cancellation
or expiry, only the interest that belongs to it ends. A dependent node or an explicitly requested
permanent recording can also keep work active.

With partial overlap, Perper keeps the work that the others need and stops the unnecessary work at a
safe boundary. Subintervals that have been accepted for publication are finished. A transaction that
was sent and whose outcome is unknown is reconciled as in §5.2. Cancellation proves no coverage of
the unfinished part.

While the answer to a start or to the move to a next attempt is unclear, the interval stays
reserved. A new request joins the same work.

The coordinator tracks the progress and the validity of every assignment. When a worker is lost or
an assignment expires, it withdraws the attempt and reconciles what is published and what is
accepted for publishing. If the whole part is still missing, it uses the same boundaries and
identifier with a new attempt number, without dividing again. If, for example, `[200, 249]` of
`[200, 299]` is confirmed, only `[250, 299]` is planned by §4.3. The new boundaries have an identity
of their own. An answer from an old attempt can neither confirm coverage nor change state. On a
temporary error, the retry respects the limits of the source and of the request. An incompatible
schema, contradicting content and an input that cannot be recovered are returned as specific errors.

When the last interest ends, the coordinator stops the sources, finishes the publications that it
has accepted, releases the executors and checks once more for new requests before it closes. A
future deadline for maintenance as in §5.5 keeps neither a worker for history nor a client
subscription open. If a request coincides with the stopping, the client repeats the discovery from
its own position. Perper explicitly waits for `_close()` on a normal stop. When a [process ends
unexpectedly](https://docs.ray.io/en/latest/core/actors/terminating-actors.html), it is not
guaranteed to run.

### 4.6. Embedding in a Rust program

The program chooses the outputs that need low latency. At startup, Perper follows **all synchronous
dependencies** down to the inputs that the program supplies. Every such node must be available
locally in Rust. Limits are set for the work and the memory of one step, including the number of
results and timers. A node that handles only batches of history, a call to Python, a remote read or
a storage request on this path gives a clear error during preparation. There is no automatic
translation of arbitrary Python functions to Rust.

1. The program connects the functions, sets the sequence and the route of every event, and allocates
   the state, the working buffers and the space for the results in advance. It restores or prepares
   the state before the first decision that can be used.
2. On an event or a logical moment, the program calls only the functions affected, in the order of
   the dependencies. They pass values on directly. This step contains no `split_range`, no Ray, no
   Python, no serialization, no dynamic allocation or release of memory, no blocking locks and no
   network or disk operations. Exceeded capacity is reported by the interruption rule that was set
   in advance.
3. A slower branch can supply a **separate asynchronous input**. A whole version is prepared outside
   the loop. Between steps, it is made available together with a sequence number and the actual
   position of receipt. The program sets the permitted age, the order of the versions and the
   behavior when one is missing. While a step reads it, the version stays unchanged. The old version
   is released outside the loop. Turning a direct dependency into such an input is an explicit part
   of the definition.
4. If history and recovery are needed, the program passes on the data and the decisions about their
   order through a limited buffer with memory of its own. The receiver does the writing as in §5–6.
   A slow writer does not hold up the execution. Under overload, the information about the missing
   positions is kept outside the full queue. Without recovery from the primary input, the section
   affected stays uncovered.

A value that is obtained locally is available to the program at once. That alone does not certify
that it is durable. A replay also needs the actual deliveries of the asynchronous inputs. Local
execution removes the cost of a remote call. The latency of a particular graph has to be measured.

## 5. Durable history and recovery

### 5.1. From the worker to a publication in Delta

A durable `VirtualDataset` has one logical Delta table. The Rust adapter applies one and the same
contract for clients in Python and in Rust. Writing is outside the embedded step of §4.6. One task
can give several subintervals. One subinterval can take several Parquet files. One transaction can
publish subintervals from different tasks together.

**How the writer tracks the size.** It feeds the data to Parquet gradually. For every open file, it
uses the current estimate in bytes from the [Rust
`ArrowWriter`](https://docs.rs/parquet/latest/parquet/arrow/arrow_writer/struct.ArrowWriter.html).

`estimate for the file = bytes_written() + in_progress_size()`

The first number is the volume already written. The second is the expected encoded size of the
current row group. After every feed to the writer, the estimate is computed anew. Earlier estimates
do not add up. When the group is written, its actual volume goes into the first number. There is no
separate encoding just to measure. The size of the input table in Arrow has no part in this
calculation.

A large input batch can be fed in pieces, and single rows can be grouped. When the deadline passes
or the input ends, the waiting rows of a partly filled input batch are processed as well. Whether
the target is reached is checked between feeds. The last piece, the compression and the closing
metadata can bring the final size above or below the target. A single admissible row can exceed the
target on its own. It is kept whole. Once the file is closed, its actual size counts.

[`ArrowWriter::flush`](https://docs.rs/parquet/latest/parquet/arrow/arrow_writer/struct.ArrowWriter.html#method.flush)
finishes a row group in the current file. The writer can do this several times without closing the
file. Publishing in Perper also needs a proven range and a confirmed transaction.

**What happens at the size, the deadline or the end as in §2.6**

1. **The worker proves the progress.** For history, the continuous finished section of the task that
   has not been submitted for writing yet can be published. For live input, the exact positions in
   the partition are kept (§6). Reaching the threshold only triggers the check for completeness.
2. **The writer** finishes the necessary files for the proven section, including the smaller ones if
   it crosses physical partitions. Their names are unique to the attempt. The files can be prepared
   and uploaded in advance. After the upload, the writer hands over the descriptions for this
   section together, as in §4.3. Data beyond the proven boundary stays out of the publication.
3. **The coordinator** checks the generation, the attempt, the input versions, the boundaries and
   the coverage that is already accepted. When it can write, it includes the compatible finished
   subintervals in one transaction. With four finished parts out of six, it can publish the four at
   once. It does not wait for the others, for more volume or for another `flush_interval`. While a
   transaction is in progress, the next finished parts gather for the next publication. Different
   tables are published independently.
4. **Visibility.** The coordinator includes the checked files through their descriptions, without
   moving the rows through itself. The same transaction adds service records about the coverage, the
   number of rows, the particular subintervals and their identifiers, the input versions, the
   checkpoints and the positions of the source. On success, the data and their description become
   visible together, even if the answer is lost. The reader can already use this subinterval while
   the worker is still producing the next parts. With the first publication of coverage, the
   descriptor of the dataset enters in the same transaction (§5.6). Updating the catalog holds up
   neither the readers nor the end of `ensure_data`.

The service records have an explicit type and can be in separate files of the same table. Checking
the coverage does not require reading all values. The descriptions stay available after files are
compacted and are hidden from `enumerate_*`. An interval that is proven to be empty needs only
service records. The files with service records are created for the publication that they belong to.
Their size is not added to that of the user files. A timer without new records or progress creates
no version.

When the state is large, the writer first uploads and checks an immutable object, and only then
publishes the reference, the format, the size and its checksum with the positions that belong to it.
A checkpoint of the function as in §3.3 and a checkpoint of the Delta log serve different purposes.
The stored reference counts towards the size of the Parquet file. The volume of the external object
is recorded separately.

| State of an interval | Action |
|---|---|
| Uncovered | If filling is allowed, it is reserved for assignment. A part that cannot be recovered is reported with its boundaries and the reason. |
| Reserved for planning, assigned or running | A compatible reader joins. After an unclear or lost attempt, the progress is reconciled before a retry. During that time, the interval stays reserved. |
| Accepted for publication | The checked description stays with the coordinator. The worker can go on with another part. A new reader waits for the same publication. |
| Outcome of the publication unknown | After a lost answer, the log is checked. Until this is settled, no success is recorded, and the same part is not assigned for writing again. |
| Covered | It is read from the chosen version. With zero rows, it was published as empty, or it is a declared gap, which `find_incomplete` shows (§5.4). |

**The boundary of completeness.** The source declares how it proves the end, for example by
exhausted pages in a fixed archive or a confirmed sequence of input positions. If completeness is
proven only when the retrieval ends successfully, a smaller file alone will not make the first read
come sooner. The author can report checked intermediate boundaries through `self.context` or offer
smaller parts that can be checked on their own, as in §2.5.

When reading history, the whole group with the same key is kept together. If the last group is still
open, the writer can submit the finished groups before it. To do so, it keeps the unconfirmed end
apart from the data that are ready to be published. A large group can be written to several
consecutive files. Until its end is proven, they are outside the visible history. They then enter
together with the coverage in one transaction. After an interruption before that boundary, none of
these files proves coverage.

The end of a batch, the last key seen, a successful upload and the absence of rows do not by
themselves prove completeness. A derived result requires coverage of all necessary input sections,
the lookback included. A filter can rightly give zero rows. Coverage does not prove that every
single record is stored: there can be a declared gap (§5.4), and a late record of a live input can
still wait for its publication (§6.2).

### 5.2. One visible result after a retry

For every table, one Ray namespace is designated to manage the publishing. The other clients read
what is published or assign work there. `VirtualDatasetActor` is also the publisher of the dataset.
The naming directs the requests. The right to write is checked in the table itself as well. [Two
appends can be compatible for Delta](https://docs.delta.io/concurrency-control/). Perper therefore
checks the logical parts even when the files have been written successfully.

1. For every publication within one task, the particular computation and the exact subinterval or
   the input positions are told apart. The identifier of the task alone would confuse the second
   subinterval with a repetition of the first. When the same result is repeated, it keeps its
   identity (§3.1). Before publishing, coverage, input revisions and content are reconciled. The
   descriptions are compared, and the checksums over the logical records in the agreed order. In a
   retry, the compression, the number and the boundaries of the files can differ. Even then, the
   covered part is recognized by its records. Losing the worker after the part has been accepted
   does not invalidate the checked files.

   For keys that are already published, the versions of the inputs, the records and the artifacts
   decide. If late records that were added to these keys are among the records, they must have come
   from the same versions of the inputs too. The position of the source is stored with what was
   published first, but it is not compared: two processes can read the same records from different
   places, for example from an archive and from a live connection.
2. When the coordinator changes, the new one publishes the next generation number and its own
   identifier in the table. The generation takes effect with a successful transaction. Every
   publication, the change included, checks the right to write and the coverage in version `v` and
   tries **only version `v+1`**. The old process ends its writes when the generation changes. A
   repetition of an old task cannot acquire a new generation.
3. After a conflict, the write is not moved to a next version automatically. The current state is
   read, the right to publish is checked, and only the uncovered remainder is prepared. With partial
   overlap, the files are divided or built again for this remainder. After a lost answer, the same
   check is made. An identical part that is already published counts as a success. After a new
   division, the covered keys and the versions are compared, even if the identifiers of the parts
   differ. Contradicting content is an error. After an unclear outcome, the reconciliation is awaited
   before the interval affected is confirmed or assigned again.
4. The [transaction number of the
   application](https://github.com/delta-io/delta/blob/master/PROTOCOL.md#transaction-identifiers)
   can record the progress of the publisher. A single number does not show which intervals were
   finished out of order. When a [Ray actor
   restarts](https://docs.ray.io/en/latest/core/fault-tolerance/actors.html), Perper recovers the
   coverage and the positions of the producer from Delta and reconciles the journals that are
   available. The reader keeps its own position and, if needed, renews the request for filling with
   the same identifier. Tasks for permanent recording are recovered from their stored configuration.
   The new coordinator checks what is published and assigns only what is necessary. A file in S3
   that is outside the log proves no coverage.
5. The table also keeps **facts**: named values in its service records, for example the declared
   gaps of the live input. A **role** is such a fact, `role/<name>`. It stands for a duty that one
   writer has at a time: `live/<partition>` for the live input of a partition, `canonical` for the
   work of `CanonicalWriter` (§6.1). Its value is the holder and the epoch, which counts from 1 how
   often the role has changed hands. A writer claims one or more roles in one transaction without
   data, all of them or none. The last claim holds. A claim can also require that a certain epoch is
   still the last one. Claiming a role that the writer still holds changes nothing. A publication
   names the claims that it depends on. If one of these roles has been taken over, it is refused
   with `FencedError`, which names the role. The right to write to the whole table (point 2) comes
   before the roles. When another process opens the table for writing, the earlier one can publish
   nothing more, whatever roles it has claimed, and the error names no role.
6. A publication can change facts together with the data, and it can name the values that facts must
   still have. A fact that it changes must be absent or have the new value already, unless the
   publication names the earlier value. Otherwise it is refused with `FactChangedError`, and what
   was computed from the earlier value has to be computed again. The roles are checked first, then
   the facts, the coverage and the content, all against version `v`. A publication that is already
   there as a whole, with the same content, succeeds even if a role or a named value has changed
   since. So it can be repeated after a lost answer. The right to write to the table is checked in
   this case too.

This contract requires [atomic creation of a new log
entry](https://github.com/delta-io/delta/blob/master/PROTOCOL.md#creation-of-new-log-entries)
without overwriting, reliable discovery of all confirmed versions and control over the [attempts of
delta-rs](https://docs.rs/deltalake-core/latest/src/deltalake_core/kernel/transaction/mod.rs.html).
For the chosen version and S3 service, it has to be proven that an outdated attempt cannot write
`v+2` after checking `v`. If needed, the delta-rs interface for [writing a particular
version](https://docs.rs/deltalake/latest/deltalake/logstore/trait.LogStore.html#tymethod.write_commit_entry)
is used. Without this guarantee, a write returns an error. Reading creates no test objects. Parallel
attempts can repeat physical work. External actions of the client remain its own responsibility.

### 5.3. Repeatability and retention

- **Reading one version.** `to_stream(version=...)` reads exactly this version, from the first
  record to the last. At the first interval that this version does not cover, it ends with
  `UncoveredError`, and nothing is filled. It passes through a declared gap (§5.4). Later
  corrections and late records do not change what such a read gives.
- **Reading that fills.** Without a version, a read takes the latest one and gives its records up to
  the first uncovered interval. It requests the filling of this interval, takes the latest version
  again and goes on from its position. If everything is covered at the start, it reads a single
  version. Otherwise the records can come from several versions, one after the other. Sections that
  were already given are neither compared with the later versions nor given again. Whoever needs one
  version for the whole interval first awaits `ensure_data` and then reads a fixed version.
- **Inputs.** The worker reads each stored input from one version during an assignment. Every
  published part records the identity, the version and the range of these inputs. Two parts can be
  computed from different versions of one input. There is no common transaction between tables.
- **Corrections.** A correction is a new version of the table that it belongs to. Perper computes no
  dependent results again by itself. That is the task of the application. `corrected_between` shows
  which keys were corrected between two versions, `parts` shows from which versions of the inputs a
  result was computed, and a subscriber gets `Invalidated` (§6.2). The application finds the output
  intervals affected, computes them again and publishes them as corrections of their own. For state
  that accumulates, it goes on until the state and the following inputs are proven to match, or to
  the end, and it does not use a checkpoint from before the change of the input. The datasets in
  Python have no method yet that publishes a correction. For now this takes `replace_interval` of
  the publisher in the Rust adapter. The old result can be reproduced as long as the versions that
  took part are available.
- **Cache.** Reading loads the necessary objects or parts of them. The key includes the storage, the
  scope of access, the table and the immutable identity of the object. A partly downloaded file is
  never offered as finished. Removing the local cache does not change the results.
  With `cache_max_bytes`, the least recently used copies are deleted. A process looks at all copies
  in the folder when it stores its first one there, and again when a new copy does not fit into what
  the last look has left for it: at most a fiftieth of the limit. A look aims at 98% of the limit, in
  whole bytes, and stops between that and the limit if the next copy to delete is a big one. What is
  left is counted for the real path of the folder, so links and relative paths lead to the same
  count. A copy under another limit than the last one leads to a look too, and so does the next copy
  after one without a limit or after a look that has failed. A process created with `fork` from one
  that counts already looks after each of its copies.
  So one process keeps the limit, and each further one that stores in the same folder can exceed it
  by at most a fiftieth. This is for the same limit everywhere and for copies that are stored
  completely: those that are being stored at the moment can exceed it for that time.
- **Retention.** [Reading old versions](https://docs.delta.io/delta-batch/#data-retention) needs
  both the files that belong to them and enough of the log. For a long read or an experiment that
  must be repeated, the version and the dependent objects are protected for the time needed (§5.5).
  This does not require recording the position of every batch. An expired version is reported
  explicitly.
- **Reading without a trace.** `to_stream(pin=False)` only reads: it writes nothing to the storage,
  fills nothing and does not start the source. At the first uncovered interval it ends with
  `UncoveredError`, and live records are refused. Such a read does not protect its version. By
  default, reading protects it.
- **A version that has disappeared.** `describe_version`, `parts`, `find_gaps(version=...)` and
  reading a fixed version with `pin=False` compare its files with the storage itself. If one is
  missing, all of them return `VersionUnavailableError`, even if the local cache still holds copies.
- **The log is read once.** A process remembers the versions it has loaded, across all storage that
  it opens. The key is the storage, the access scope, the stream and the version. What is remembered
  replaces only the reading of the log, not the question to the storage. Each version is recognized
  by one fingerprint of the names and ETags of all files with a number up to and including its own
  that are directly in `_delta_log/`: the commits and the checkpoints. Files in subfolders do not
  count. The fingerprint is computed from a listing of the files. If the storage gives no ETag for
  one of them, the version is not remembered. The same holds if a name appears twice: a key with `/`
  at the end is shown under the name without it. If the fingerprint is different or missing, the
  version is forgotten and loaded again from the beginning. This also happens after the log is
  cleaned up. A new checkpoint therefore costs one new load of every remembered version from its
  number onward, while older versions stay remembered. These are the checks:
  - the first load lists the log before and after reading it, and remembers the version only if the
    fingerprint is the same. A listing takes one request per page of up to 1000 objects;
  - using a remembered fixed version again takes one listing: of all files of the table without
    protection, and only of the log with protection. The protection itself has requests of its own
    too;
  - for the latest version the log is listed. If there is none newer than the highest known one,
    nothing else is read. Otherwise only the newer commits are read and the log is listed once more.
    Of several readers in the process, one reads them, and the others wait and take what it has
    found if that is no older than their own listing;
  - rows are checked as before: SHA-256 of every file each time it is opened;
  - with the latest version, and when reading with protection, a missing service file may be noticed
    only the next time the log is loaded. The rows returned are correct. A missing file with rows is
    an error as soon as it is needed and the cache has no copy of it;
  - a fixed version without protection is remembered only after all its files have been found. With
    protection they are looked for only if there is a newer version, because the cleaning does not
    take the files of the latest one. When the question is about the latest version, its files are
    not looked for before it is remembered;
  - an error is not remembered, and a process created with `fork` starts without remembered
    versions.

  Up to about 256 MiB is remembered, and the least recently used goes first. A version that is
  bigger than that alone, with some 16,000 files, does not count towards it and pushes nothing out.
  Only one such version is remembered, the last one: its reader needs that memory anyway, and
  without a limit on their number there would be none on the memory. So at most 256 MiB and the
  biggest version are remembered. That is no limit on the memory of the process: a new version is
  built before the one before it is forgotten, several tables can be loaded at the same time, and
  snapshots in use keep what they hold. Two such tables that are read in turn are loaded from the
  beginning each time. The process writes one warning for each such table, with the number of its
  files, to the log `perper.dataset`. If many of the files are small, whoever writes the table can
  join them in its maintenance (§5.5). When a newer version takes the place of a big one, the older
  one is forgotten, also when somebody has asked for it by its number. Whoever asks for that number
  again loads it once more. Then it is remembered like any other fixed version, and a newer one
  alone is no reason to forget it. What is remembered holds no connection to the storage: that comes
  from the reader. A table with 125 versions and 126 files takes about 0.1 MiB for a fixed version,
  and 1.4 to 2.9 MiB (with 2 and 61 columns) for the latest known one: only that one keeps the state
  of delta-rs from which a newer version is reached. So if the latest version is asked for after a
  fixed one, and it is newer, the whole log is read once more.
  `perper.forget_loaded_versions()` clears what is remembered. A Rust program turns this on itself
  with `Storage::remembering`.
- **Fixed inputs.** With `input_versions={"measurements": 9}` in `find_gaps` and `to_stream`,
  everything computed from another version of the input counts as missing, even if that version is
  newer. The same holds for keys with late rows from another or an unknown version, until a
  correction replaces them. Reading then returns `UncoveredError` and does not fill, because the
  source computes from the latest versions. `parts` describes only the main rows, without the late
  ones.

### 5.4. Reading published history independently

**One check for gaps.** `VirtualDataset.find_gaps` and the coordinator use one rule. The valid
confirmed coverage for the partitions and the input versions concerned is subtracted from the
request. Only when assigning does the coordinator also subtract the work that has already started
(§4.3). The query reads the fixed version, or the last one that was confirmed when the check began.

- The result is a list of ordered, maximal uncovered intervals without overlap. For several required
  partitions, their gaps are joined. When work is assigned, only what each partition lacks is
  filled. For discrete keys, the boundaries are inclusive. In the other cases, the exact boundaries
  of §3.1 are kept. Reversed boundaries are an error by §2.1.
- For a known durable dataset that is established to have no first publication yet, the whole
  interval is uncovered. For a stream without durable storage, the operation is not supported.
  Refused access, a missing fixed version, a mismatched identity or a failed check are reported as
  an error.

**Published does not mean complete.** A declared gap of a live input is published although records
in it may be lost. That is why `find_gaps` does not return it, reading passes through it, and
`ensure_data` does not ask the source for it again. `find_incomplete` returns the uncovered
intervals and the declared gaps together, for the same partitions and version. Outside them, this
version knows of no loss. That does not prove that every record is stored: a late record may still
wait for its publication, and the loss of a late record is not always reported (§6.2). A gap of an
input cannot be seen in the dataset that is computed from it, so the input has to be asked too. The
result is not meant for a loop with `ensure_data`: only `fill_gap` closes a declared gap.

**The position is with the reader.** Every `VirtualDatasetStream` reads through the Delta adapter
and the common local file cache. Every enumeration remembers its version, partition and next
position. For equal keys, the exact record is remembered as well. Finished history needs no worker,
no queue of rows for each reader and no confirmation to the coordinator after every batch.

1. **When data is available**, the reader checks the coverage and reads the next section that it can
   reach. The same holds for a dependent node in the graph that uses a durably stored input. Reading
   from a fixed version keeps the chosen version, as in §5.3.
2. **When there is a gap and filling is allowed**, the necessary interval is requested. The
   coordinator keeps the interest in the work as in §4.3. It can signal those who wait with the
   version and the newly covered intervals. The notice carries no user rows and does not certify
   that anybody has read them.
3. **While waiting**, the reader compares the coverage again after its interest has been registered,
   so as not to miss a publication at the same moment. It also checks after a notice, when the
   connection breaks, when the waiting time runs out and before it announces the end. If a notice is
   missed, repeated or late, the checked version of Delta decides. A missed notice thus does not
   leave the reader waiting forever. Later records do not permit skipping a hole.
4. **After the publication**, everyone continues from their own position. The interest in the
   filling ends when the request is covered, even if the reader still has much to read. A slow
   reader does not hold up the worker for history and does not decide when it publishes. If the
   local position is lost, resuming needs a position that the client has saved, or a new
   enumeration.

When several partitions are read by a common key, the next record is delivered once the other
partitions can no longer give an earlier one. For live input without such a guarantee, the order
within each partition is known, and an explicit rule for merging is needed. After an error in an
uncovered part, the client knows its boundaries and which results it received before the
interruption.

Simultaneous requests share one filling of what is missing for the compatible computations. The
reads themselves can differ in their cost for network and decoding. The notices and the file cache
speed up reading. Correctness depends neither on receiving every notice nor on a cache that has been
kept.

### 5.5. Background maintenance

Frequent publications can pile up [many small
files](https://docs.delta.io/best-practices/#compact-files). Grouping finished files in one
transaction reduces the number of transactions. Perper joins the small files with **`OPTIMIZE`** and
then checks which obsolete files it can remove with **`VACUUM`**. The application decides whether
and where this runs. Reading and starting a process do not wait for it. A publication can wait for a
part of it, as described below.

**One target for writing and compacting.** Every compaction uses `target_file_size_bytes` of §2.6.
Perper chooses the files and joins them itself. It does not use
[`OptimizeBuilder`](https://docs.rs/deltalake/latest/deltalake/operations/optimize/struct.OptimizeBuilder.html)
of delta-rs, for two reasons. After a conflict, that one moves its transaction to a later version by
itself, without the check of §5.2. It also writes the rows through the schema of Delta, which does
not keep some Arrow types, such as lists of a fixed size. Before Perper publishes a joined file, it
reads the file back and compares its content with the files that it replaces. In the log, the
operation has the usual name `OPTIMIZE`.

The log entries of early versions of Perper have no SHA-256. Before such a file is replaced, its
rows are compared with the number and the checksum of the rows that were recorded for the published
intervals. If they differ, the operation stops with an error that names the file, and nothing is
replaced. For this, Perper may also read other files that can have rows of the same intervals.

The actual size of a closed file is taken from the Delta log. A file counts as small if its size is
**below half** of the target. With a target of 16 MiB, the threshold is 8 MiB. With a target of 32
MiB, it becomes 16 MiB. A file exactly at the threshold is not counted. There is no separate setting
for this size.

**When it is triggered.** The rules below apply while a `MaintenanceRunner` works (see “Who does the
work”). After a publication, Perper updates the number and the age of the active small files from
the changes in the Delta log, without reading the content of the Parquet files. Every physical
partition is considered separately. If the table has no partitions, the whole table is considered.
The boundaries of `split_range` create no physical partitions. The following criteria apply by
default. They can be configured.

| Condition | Action |
|---|---|
| Number | With at least 32 new small files in one physical partition, Perper checks whether a compaction would be useful. |
| Age | For a weaker stream, the check is triggered 24 hours after the publication of the oldest waiting small file, even without a new request. |
| Benefit | Whichever condition applies, there must be at least two compatible files that fit into the target size together, and the plan must reduce the number of files. A lone file waits for a later change. |
| Regular look | Every `check_interval`, 300 seconds by default, Perper checks whether there is work for `OPTIMIZE` and then goes on to `VACUUM`, also for a table without new records. |

**Which files are joined.** Only neighbors by their smallest key. A group is closed when the next
file does not fit into the target or is full. Between the pieces of a joined file, no other file
thus begins, and for any key there can be at most one more file to read. The price is that some of
the files stay below the target. The sum of the input sizes of any two neighboring groups is above
it when they are in one physical partition and there is no separating key between them. A new small
file that is left alone after a group that contains no new small file takes the last file of that
group, if the two fit together. A small file without room at its neighbors can stay alone. It does
not count towards the number and the age of the others, so that a compaction does not start at every
publication. The service files are all read when the table is opened. For them, only the number
therefore matters, and they are gathered without regard to order.

`MaintenanceConfig.separating_keys` lists keys that no joined data file crosses: the rows before
such a key and the rows from it onwards stay in separate files. A file that already contains both is
not joined with anything and does not count as waiting. By default, there are no such keys. The list
is not stored in the table, so everyone who maintains the table must pass the same one.

The age is counted from the publication of the file, whatever the keys in it. When the target
changes, Perper reassesses the current files by their actual size. Old files do not have to be
rewritten just because they are larger than the new target. The files of a compaction do not trigger
a new cycle on their own: a small file is new if it came from a publication, not from a compaction.
A small remainder can be joined with future files. When no compaction is useful, there are no
repeated attempts on the same files. If the deadline of the first file has passed, the appearance of
a second compatible file triggers the check at once. The age of the first survives a restart.

Every publication notifies the `MaintenanceRunner`. It reads only the log of the table and starts a
cycle at once if the plan already contains a useful compaction. With local storage, the notice is
the new version in the log itself, so it works for a publication from any process. Whether the next
version is there is checked 10 times a second. With object storage, the notice comes from the
coordinator, through which the clients of the dataset go. Waiting for a notice does not keep a
coordinator without other work alive. A failed cycle is repeated after `check_interval`, and a new
publication does not speed it up.

**Who does the work.** Perper starts no maintenance by itself. The application runs a
`MaintenanceRunner` for the datasets that it chooses, until it sets the event `stop`:

```python
runner = MaintenanceRunner({"readings": dataset}, catalogs=[storage])
await runner.run(stop)
```

A single cycle can be run with `await dataset.maintain()`. If nobody does either, files are neither
joined nor deleted, and reading and writing go on.

- **Order and deadlines.** The runner takes the tables one after another, so a long cycle delays the
  others. Its deadlines are only in its memory. After a restart it goes through all tables once and
  takes the active files and their age from the log.
- **The right to publish.** A cycle goes through the same right to write as in §5.2. On Ray it runs
  in the coordinator of §4.3. With `LocalBackend` it runs in the process of the runner, so the
  runner belongs in the process that writes the table. In another process it would take over the
  right to publish. Simultaneous requests for a cycle of one table share one cycle.
- **What waits.** While the files are being joined, new data can be published. The transaction of
  the compaction, `VACUUM` and writing a checkpoint of Delta hold the publisher until they end. A
  publication that comes in this time waits, and so does an `ensure_data` that needs it. A long
  cleaning therefore delays both.

A cycle has these steps:

1. **`OPTIMIZE`.** [Compaction](https://docs.delta.io/optimizations-oss/) rewrites the chosen files.
   Before publishing, it is checked whether the files to be replaced are still active. A conflict
   requires a new check of the plan. The reader can go on using the version that it has chosen. When
   reading, Perper determines the order by the keys and the positions of the records, independently
   of the order of the files. The identifiers, the coverage and the service records are kept. The
   change gives rise to no new events and no new computation of the dependent streams.
2. **`VACUUM`.** After the first step has verifiably ended, or after checking that there are no
   suitable files, Perper looks at the obsolete files of the whole table. The [retention
   time](https://docs.delta.io/delta-utility/) of replaced files counts from their logical removal.
   The default of Delta is 7 days. A cycle can delete older files that are eligible. The files that
   it has just replaced get a later deadline. If no files are eligible, nothing is deleted.

Before deleting, Perper checks the [candidates through
delta-rs](https://docs.rs/deltalake/latest/deltalake/operations/vacuum/struct.VacuumBuilder.html)
and takes into account long reads, kept versions and how far live subscribers are behind. The
uploaded files of current attempts and of transactions with an unknown outcome are protected too,
whichever process they belong to. The coordinator arranges between the protection of versions and
the start of the cleaning.

**An unpublished file** is cleaned up only when its writer has ended and no transaction with an
unknown outcome contains it. Before its first upload, every writer stores a record
`leases/<stream>/writers/<WriterId>.json` and then renews it. The identifier of the writer is in the
name of each of its files. A writer has ended when its record is missing or has expired by the clock
of the storage. An expired record is not restored: the writer ends with `LeaseLost`, and a new one
repeats what is not published. Only the writer that does the cleaning can report earlier that
attempts of its own have ended. The two sides act in opposite order, so that they cannot miss each
other:

- `VACUUM` announces the files in `cleanups/`, then reads `writers/`, then `commits/` and finally
  the latest version of the table. It deletes only announced files that are still not needed after
  all these reads.
- The writer records its transaction in `commits/`, then checks that its own record still holds, and
  only then sends the request. If the record has expired, it does not send it. This check is made
  before the first request only. If the answer to a request that was sent in time is lost, the same
  request for the same version can be repeated after the record has expired. The first one may
  already have been carried out, only one of them can create the version, and `commits/` still
  protects the files.

A transaction with an unknown outcome protects only its own files and does not postpone the rest of
the cleaning. The files of an earlier version of Perper have no writer in their names. They count as
abandoned if the generation in the name is lower than that of the table, or if their attempt in the
current generation is known to have ended.

If needed, the retention time of the table is extended or the cleaning is postponed. A single check
of the list of files in advance is not enough when there are concurrent changes. The necessary [log
entries](https://docs.delta.io/table-properties/) and the external objects of §5.3 are kept
separately. A version that is kept for long needs all three protected.

**Protection for an edition.** An edition that is published from a given version keeps it with
`await dataset.protect_edition("2026-12", 17, owner=..., manifest_sha256=...)`. The record is in the
folder `leases/<stream>/editions/<edition>/`. It is not renewed and does not depend on the process
that created it. It holds until `release_edition` or until the end of `until_utc`, if that is set.
The time is measured by the clock of the storage, both when recording and in `VACUUM`. A time that
has already passed is refused.

- Every `VACUUM` reads these records itself, without the caller having to pass the versions. A
  damaged record stops the deletion.
- Every attempt has objects of its own with a unique name. It first keeps the version with a
  temporary `<attempt>.pending`, which is renewed like any `pin`. It then checks that all files of
  the version are there and that no running cleaning has selected them. Otherwise
  `VersionUnavailableError` is returned, as it is for a version with nothing published, such as the
  empty table before the first publication.
- After that, it creates the record `<attempt>.json`. This only announces the intention: it is not
  shown in `list_editions` and protects nothing. It holds the time of the storage by which the
  attempt must be marked: before the others can take the temporary record for expired, and before
  `until_utc`.
- Then it creates the mark `<attempt>.confirmed` to check the time of the storage. The attempt goes
  on only if the mark was stored in time. Nobody else reads it.
- Finally, it creates `<attempt>.settled`. **The edition exists from this moment on.** Only this
  object decides, and the storage allows it to be created only once. Empty, it means a confirmed
  edition; with a content, it means a refused attempt. Its time does not matter, so every copy of
  the storage has the same editions, whenever the objects in it were stored.
- The request for `<attempt>.settled` can arrive after its sender has given up. While there is no
  clear answer, the temporary record is left to expire on its own. After a failure, the files can
  therefore stay for as long again as a `pin` is valid.
- Whoever relies on an attempt being over refuses it first: `VACUUM` before it deletes the files, a
  release, and an attempt with other terms. If the refusal fails, the edition already exists. A late
  request thus cannot confirm an edition whose files are deleted.
- A release creates `<attempt>.released` and then removes the record. It returns `True` only if the
  edition existed. If the attempt is still running, that attempt gets `LeaseLost`. An edition with a
  damaged record can be released in the same way.
- Neither `<attempt>.settled` nor `<attempt>.released` is ever overwritten, so what `VACUUM` has
  read about them stays true during a simultaneous release too.
- Both objects are kept for at least 24 hours after the record is removed, whenever they themselves
  were created, so that a repeated request cannot bring the edition back. S3 rejects requests that
  were signed more than 15 minutes ago.
- Whoever removes a record creates a new `<attempt>.removed-<id>` right before. The time counts from
  the last such object, so it starts anew if the record appears again and is removed again. `VACUUM`
  deletes the objects of the attempt only if the record is missing in two consecutive listings of
  the folder and the time has passed according to the second. It thus also sees every simultaneous
  removal. If there is no `<attempt>.removed-<id>` at all, `VACUUM` creates one.
- After an error of the storage or `LeaseLost`, the outcome is unknown. As soon as the edition is
  shown in `list_editions`, it protects the version. Calling again settles the outcome.
- A repeated call with the same terms after the confirmation adds nothing. Other terms for the same
  edition are refused until it is released. Of simultaneous attempts with different terms, at most
  one succeeds, and both may be refused. An interrupted attempt stands in the way of other terms
  only until its time ends.
- An expired record protects nothing and stays in `list_editions` until its owner releases it.
- Perper does not delete log entries and external objects. The checkpoint only makes opening faster.
  If such cleaning is introduced, it must respect the same protections.

**Rights in S3 by role.** The prefixes are relative to the root of the storage. “Read” includes
`GetObject` (and `HEAD`) and `ListBucket` for the prefix, “write” is `PutObject`, and “delete” is
`DeleteObject`. For `tables/`, “write” also includes `AbortMultipartUpload`.

| Role | Read | Write | Delete |
|---|---|---|---|
| Reader with `pin=False` | `tables/`, and `catalog/` for searching | none | none |
| Reader with protection | as above, `leases/*/pins/`, `leases/*/cleanups/` | `leases/*/pins/` | `leases/*/pins/` |
| Publisher of an edition (`edition-publisher`) | `tables/`, `leases/*/editions/`, `leases/*/cleanups/` | `leases/*/editions/` | `leases/*/editions/` |
| Coordinator and workers | `tables/`, `catalog/`, `artifacts/`, `leases/` | `tables/`, `catalog/`, `artifacts/`, `probes/`, `leases/*/pins/`, `leases/*/commits/`, `leases/*/writers/` | `probes/`, `leases/*/pins/`, `leases/*/commits/`, `leases/*/writers/` |
| Maintenance with `VACUUM` | as the coordinator | as the coordinator, `leases/*/cleanups/` and `leases/*/editions/` | as the coordinator, `tables/`, `leases/*/cleanups/`, `leases/*/editions/` |

Files with rows from 16 MiB upwards are uploaded in parts. If such an upload fails, Perper aborts
it, so that no parts are left. After a crash of the process or without the right to abort, the parts
stay until a [lifecycle rule of the
bucket](https://docs.aws.amazon.com/AmazonS3/latest/userguide/mpu-abort-incomplete-mpu-lifecycle-config.html)
removes them. Such a rule is recommended.

The publisher of an edition reads `leases/*/cleanups/` to notice a running `VACUUM`. It needs no
access to `probes/` at all: it checks that the storage refuses to create an object twice with its
temporary record in `leases/*/editions/`. `VACUUM` deletes there only expired temporary records,
records of refused and released attempts and objects left without a record, even when there are no
other files to delete. It writes there only `<attempt>.removed-<id>` and refusals of attempts whose
time has passed and of attempts that have lost.

After an unclear outcome of `OPTIMIZE`, the log is reconciled before going on. After an error in the
first step, there is no transition to deleting. After an interrupted `VACUUM`, it is checked again
what remains eligible. Errors are recorded, and the work is planned again, without repeating a
compaction that was published successfully.

### 5.6. How stored datasets are found

Every durable dataset has **one short descriptor**. The addresses of the table and of its descriptor
follow from the identity of §3.1 and the root of the storage. For a known dataset, Perper opens the
table directly. The catalog is needed only for searching.

1. **Writing.** With the first publication of coverage, also for an interval that is proven to be
   empty, a service record enters in the same transaction, with the name, the version of the
   definition, the identifier, the visible parameters, the key, the schema and the identity of the
   inputs. It stays in the current version of the table. After the confirmation, the coordinator
   stores a copy for searching under a separate S3 prefix, outside the Delta tables. Every dataset
   has an object of its own. Storing the same descriptor again is safe. New intervals, the workers
   and the positions of the readers do not require an update of the catalog.
2. **Searching.** For `list_instances`, the adapter [lists the objects in
   pages](https://docs.aws.amazon.com/AmazonS3/latest/API/API_ListObjectsV2.html). For a known
   family, only its prefix is listed. Every descriptor that is not in the cache needs a read of its
   own. Unchanged descriptors are used again as in §5.3. The given parameters are compared by type
   and value. All matching versions of the definition are returned, also without a local
   registration. When the chosen dataset is opened, its identity and the [identifier of the Delta
   table](https://github.com/delta-io/delta/blob/master/PROTOCOL.md) are checked. The exact coverage
   is always read as in §5.4.
3. **Recovery.** A new dataset can already be readable while it is still missing from the list.
   After a crash following the confirmation in Delta, the coordinator restores the descriptor when
   the dataset is next opened for work. The background maintenance of §5.5 can also restore the
   whole catalog from the managed tables, without new computation. It finds the tables directly
   under the root of the storage. A descriptor is deleted only after it is confirmed that its table
   has been taken out of use.

The list is a report of the datasets that are available at the time of listing. It does not fix a
common version of the tables. An error while reading a page is reported, so that a partial list is
not taken for a complete one. The rights to list can be narrower than the rights to read directly.
The descriptors and their local cache respect the scope of access. They and the names of the objects
contain no credentials and no private parameters of the source.

## 6. From history to live data

### 6.1. Joining without a gap

This section describes subscriptions to a shared stream. An embedded program with an input of its
own can pass records on to it asynchronously. The moment of the local computation and the moment of
the confirmation to the subscribers are independent.

Support for live input is a property of the definition. To learn about the current work, it is
enough to ask the [coordinator that already exists in
Ray](https://docs.ray.io/en/latest/core/actors/named-actors.html) for the assignments in force by
partition. The query creates no actor, no worker and no subscription. An unreachable cluster means
an unknown state. On joining, the current state is always checked.

1. With `enumerate_from(a)`, the coordinator registers the interest of the reader. It connects the
   reader to the active worker of the partition or starts one. The worker holds the incoming batches
   in a limited buffer and establishes a boundary in the sequence of the source up to which the
   history can be recovered. The coordinator ties this boundary to the version of what is stored and
   to the position of the subscriber.
2. `split_range` is applied as in §4.3 only to the finite section of history from `a` to the
   established position. If the position is within a group of equal keys, the exact records are
   compared too. The live worker keeps accepting records. Where the two overlap, Perper compares
   identity, revision and content. Two different events with one and the same key are both kept. One
   and the same record is delivered once in a continuous enumeration.
3. After catching up, reading continues from the first position that follows. For a derived stream
   with state, the current instance starts from the checked state at the boundary and processes the
   held events in order. If it already serves another subscriber, the new reader catches up from the
   results, without feeding the running instance again. Without a common position or an overlap that
   can be checked, an interruption is reported. Different content for one and the same record in the
   history and in the live input stops the readers of the partition with an error about the
   contradiction. Nothing after this key is delivered or published. The same holds for every retry
   as long as the contradiction is there. If the live input ends before its first record,
   `enumerate_from(a)` delivers all available history from `a`.
4. When the live worker changes, the coordinator cancels the previous assignment and gives the
   partition a new one. Every delivery carries a generation and an attempt number. After the change,
   the receivers reject late batches of the previous assignment that they have not accepted yet.
   Records that are already published stay valid. To continue, the last safe position, the
   preliminary deliveries and the data of a repeated read are reconciled. A section that cannot be
   recovered is declared explicitly.

With `enumerate_live()`, the start is the position of the registration in every partition. For the
open continuation and for a purely live subscription, `split_range` is not called. Publishing older
input positions late does not turn them into new events. `start_live`, `heartbeat` and `stop_live`
manage the interest of the particular client. `close` releases its resources and does not end the
subscription of anybody else.

Live records are delivered in the order in which the partition accepted them. A correction for an
old key has a new position. A source that permits such corrections describes whether they are
separate records in the stream or a new version of the history. When history that has already been
read changes, a subscriber gets `Invalidated` with the intervals affected, to read them again
(§6.2). `enumerate_from` gives records only: it writes such a change to the log of the program and
goes on, and at a gap it ends with `GapError`. A comparison with the largest key seen alone would
lose the correction.

**Changing between two captures of one stream.** `CanonicalWriter` publishes one dataset from
several independent captures. Changing from one to the other requires a proven place:

- The two sides agree in a window of enough rows, which starts and ends with a row that occurs
  exactly once in each of them.
- A row that only one side has, in a range that the other declares to be complete, refuses the
  change. This holds equally for both sides, before and after the window, and also for rows with a
  key up to the last published one. A difference is permitted only at a declared gap. If the row is
  merely late, the change becomes possible once the other side receives it too.
- While the check is running, the channel does not publish. It is held for a finite time. After
  that, or when the change is refused, the current capture goes on, also when the caller has been
  interrupted. The time limit applies to the publication itself as well. When it passes, it ends the
  reading, the writing of the files, the comparison and every upload before the transaction,
  including one that has already started. Waiting for a previous write does not extend the limit and
  ends with it too. The limit is checked for the last time immediately before the request that
  starts the transaction in Delta. If it has passed by then, nothing is published, and the current
  capture stays in force. A request that was sent in time can be repeated after the limit if its
  answer was lost. The same transaction is repeated for the same version, because the first request
  may already have been carried out.
- When it is not clear whether a version has been published, the step ends with an error, and
  `CanonicalWriter` continues from the stored state. Before it reads that state, it publishes one
  service version. After this version, the unclear request can no longer be carried out, and what is
  read is final. If the storage does not answer, the next step first repeats the reconciliation, and
  until then it publishes nothing.

### 6.2. When a live record is visible

For a durable dataset, ordinary reading sees the published data. With `subscribe`, a client can also
get the new live records before they are published. This channel does not wait for the target size,
for `flush_interval` or for a write to Delta. Catching up with the history stays as in §5.4.
`unsubscribe` ends the subscription that it belongs to. The ordinary enumerating operations keep the
formats of §2.1. With `poll_interval`, a subscription follows only the stored table, without early
delivery, and needs no live source in its process.

A subscription gives these events, which are classes in `perper.live`:

| Event | What it says |
|---|---|
| `Rows` | New records of one partition. A live record that is given at once also has the name of its input. Records from the storage, and those that `ordered` has put in order, have none. |
| `Watermark` | All inputs of the partition have reported that they are done up to this key. It does not say that the records are published. Some may be lost in declared gaps, and a late record can still come. |
| `Gap` | In these keys, records may be missing for good. It names the input, the symbols and the reason. A subscriber can have received some of these records earlier, although they are not in the table. |
| `Uncaptured` | Nobody has stored these keys: the capture began later or stood still. |
| `Invalidated` | Among keys that were already given, the table has changed. It names the intervals and the version. Whoever needs them reads them again. |
| `Interrupted` | An input has failed and is being started again. |
| `SplicePending` | The partition is waiting for a change between two captures (§6.1). It is given only with `poll_interval`. |
| `Ended` | The input of these partitions has ended, and Perper knows of nothing from it that still waits for publication. It does not prove that a particular record is stored: declared gaps may remain, and the loss of a late record is not always reported (see below). |

There is no event for each publication: a subscriber is not told which of the records that it got
early are published by now. `Watermark`, `Ended`, the absence of a `Gap` and the coverage do not
tell this either. `find_gaps` checks only the coverage, and the keys of a declared gap count as
covered, although records in them may be lost. `find_incomplete` shows the declared gaps too, but
where it shows none, a late record may still wait for its publication. Whether a particular record
is published can be seen only in the stored rows themselves: the application reads them from the
table, for example with `to_stream(pin=False)`, and looks for the record. Until it has found the
record there, its own copy can be the only one. A subscription with `poll_interval` gives only rows
that are already stored.

Perper does not follow what a subscriber computes from early records. After a `Gap` or
`Invalidated`, the subscriber itself decides which of its results no longer hold.

What is left after a crash depends on `LiveConfig` and on the source:

| Setting | Guarantee |
|---|---|
| `journal_dir` names a local directory | Every record is synchronized to the journal there before anybody gets it. After a crash of the process, the next capture that finds this directory recovers what was not published. If the disk is lost too, a source with history gives the records again on request. For any other source, they become a declared gap, except for the late records described below. |
| `journal_dir=None` | Allowed only for a source with history. Until they are published, the records are only in memory. After a crash, the source gives them again on request, except for the late records described below. |

The loss of a late record is not always reported if its key is already published. Without a journal,
only the process that captures remembers that such records still have to be published. With Ray, it
is the process of the coordinator. If this process is lost, nobody knows of these keys any more, and
no gap is reported. The same can happen with a journal if its disk is lost.

The rest of this section describes the capture with a journal.
The Perper adapter in the live worker keeps and synchronizes the journal, outside the embedded loop.
The coordinator receives descriptions and positions. The rows are delivered directly from the
buffer, the journal or the storage. Every batch has a length and a checksum. A write that was
unfinished at a crash is not recognized as delivered. A declared gap, also one caused by a full
journal, is stored durably before it is reported. The space for it is reserved in advance and is
part of the budget of the journal, so the gap can be seen after a crash too. When an older journal
without such space is opened, the space is set aside as soon as it fits into the budget, at the
latest after what is published has been released. Until then, the journal accepts no new records,
and the budget is not exceeded. The journal is released after the publication has been reconciled.
Losing the machine can destroy unpublished records. Where resistance to that is required, the source
must support repeated reading. A result on a preliminary input cannot be confirmed until all its
inputs and the revisions that belong to them are confirmed. A stream that is not stored itself
follows the guarantees of its sources.

### 6.3. Subscribers and limited resources

Perper does not store the position of a subscriber. While a subscription lasts, it goes on by itself
after an interruption of the source. An application that has to go on after a restart of its own
saves the key of the last `Watermark` of each partition and subscribes again from the key after it.
What it had received beyond this key can come again. A new subscription does not report changes
among the keys before its start. `corrected_between` finds them between two versions of the table.
An ordinary new enumeration from a key includes the whole key.

For a live or temporary stream, the worker keeps a common buffer with a limited number of bytes. A
slow live subscriber catches up from the journal, from Delta or from an input that can be repeated.
For a temporary stream, only what is in the buffer or can be recovered from the inputs is used. When
the history is exhausted, the missing section is reported. When the common buffer runs out of space,
what all subscribers of the partition have read goes first. Everything that a subscriber has already
received counts as read, even if it has stopped and does not ask for the next record yet. If that is
not enough, the oldest event of the partition that takes the most space goes, even if it has only
just arrived. Neither a busy partition nor a large record thus displaces what is unread in a smaller
partition. A subscriber lags only when an unread event of a partition that it has chosen was
dropped.

The limit `buffer_bytes` also applies to everything that is kept for one subscriber alone: the
records fetched, the records for ordering between sources and the information about what has been
delivered. It applies from the registration on, also before the first read. What is available is
fetched in pieces, according to the free space. The registration “from now on” itself also fetches
only what fits. For the rest, it remembers how far it goes, and if exactly that is needed after an
interruption, the subscriber gets `SubscriberOverflowError`. Only the partitions that the subscriber
has chosen are fetched and take up space. The volume of the others does not affect its records.
`Subscription.held_bytes` shows this whole volume. When a source falls behind, the ordered reader
releases what it holds and reads it later from the storage. Where that is not possible, it gets
`SubscriberOverflowError` with the key from which to continue. The end of one source releases only
the partitions that this source finishes. The others keep their order.

**Memory and disk are managed independently of the file size.** With high compression, the input can
take many times more bytes in memory than the finished Parquet file. With many workers, the total
consumption of the machine is taken into account. It includes the held Arrow input buffers, the
writers for all open partitions and the data that is being uploaded.
[`ArrowWriter::memory_size`](https://docs.rs/parquet/latest/parquet/arrow/arrow_writer/struct.ArrowWriter.html#method.memory_size)
estimates only the part in the writer. The space for the journal and the temporary files is tracked
separately.

When memory is short, the writer can process smaller pieces and finish row groups in the current
file. If needed, it prepares smaller files and releases memory, while it keeps the unconfirmed data
for recovery. This alone neither changes the coverage nor resets the timer. If one indivisible
record cannot be processed with the resources available, the attempt returns a clear error with the
position and the reason. Merely exceeding the target size is permitted.

When publishing is delayed, the coordinator limits new assignments of history according to the
accumulated files, bytes and their age. The workers can slow down the reading of an input that can
be recovered. The live worker keeps the unpublished records in the journal or, without one, in
memory, up to `unpublished_bytes`. What does not fit is read again from a source with history. For
any other source, it becomes a declared gap. A large file and a long collecting time by §2.6 can
increase the volume to be recovered. Background maintenance can delay a publication (§5.5), and the
records that arrive meanwhile count towards the same limit.

## 7. How the library is verified

### 7.1. One implementation in three environments

The first check uses the sum of §1.1. The measurements are fed in from Python and from Rust. A
Python user makes one more batch transformation, which doubles the valid values. It gives `22` and
`34`, whether the input is local, comes from Ray or from the durable history. The embedded program
uses the sums `11` and `17` directly. The example is self-contained and can be reproduced in a clean
environment.

| Check | What it proves |
|---|---|
| Definition | Equivalent parameters in Rust and Python give one identifier. A changed parameter, version or order of significant fields gives a different one. |
| Direct execution | The minimal program compiles and works without the optional dependencies. After the preparation, allocations, releases, blocking and the time per step are recorded. |
| State | For the same events and timers, one by one, in different batches and with a recovery after the third measurement, the last value is 17. With an interruption before the fourth and a reset of the window, the result is invalid. |
| Compatibility | Different platforms or state formats without proven compatibility do not share results. A missing module, an incompatible schema and a synchronous dependency on Python when embedding are visible before the execution. |
| Asynchronous input | Delayed, swapped, expired and missing versions give the same behavior when the actual deliveries are replayed. A full archive buffer leaves an explicit gap. |

### 7.2. Sharing and history

The checks include the application on one machine, clients in a common Ray cluster, and storage in
local directories and on a small S3 server inside the tests. Optionally, they also run against a
real service that is compatible with S3. The cluster has two nodes on one machine, and each has
processes, resources and a directory for its journal of its own. A check on separate machines is a
goal.

| Check | Expected result |
|---|---|
| Enumeration | With the keys 1, 2, 2, 3, the request from 2 to 2 gives both records. Enumerating by rows, in batches and through `cache` agree. The filter and `offset` keep their meaning. |
| Shifted request | With an input of one record per key, the example `[0, 9]` of §2.2 gives the keys from 1 to 8 once, 4 and 5 included. A whole and a divided interval are compared with an empty cache, then reading from the filled cache. |
| Hole between finished parts | With 0–99 and 200–299 available, the reader first gets 0–99. For 100–199, completeness or an empty interval is proven, or an exact gap is returned. |
| New division over old history | A different division of the same computation reuses the coverage. A changed base period for normalization (§3.1) creates a separate result. |
| Two simultaneous requests | In the example of §4.3, without a crash, there is one task for every common part. When A cancels, B is not stopped. Other parameters or another version of the function do not get an incompatible result. |
| Lookback and state | For equal inputs, the whole interval, different divisions, a restart from a checkpoint and feeding record by record give the same result. |
| Correction | For a window of three consecutive measurements, correcting a value affects only the windows that contain it. The old read stays repeatable if the version is kept. |
| Crash and retry | An interruption before and after the version is written, a lost confirmation, an old and a new publisher at the same time and partial overlap do not lead to duplicated results or false coverage. |
| Subscription | A batch during catching up, equal keys, a slow client, an interruption and joining again give an accountable sequence of positions. The gaps that Perper knows of are declared (§6.2). |
| Loss of a machine | With an input that can be repeated, what was unpublished is recovered. With an input that cannot be recovered, the last safe position and the known boundaries of the gap are stated. The result affected has no durable confirmation. |
| Maintenance | A cleared cache, joined files and a checkpoint of Delta do not change the result or the positions. An expired version is reported as unavailable. |

### 7.3. Coordinator and workers

The checks below tell apart the number of clients, objects, assignments and publications. The
numbers describe particular scenarios and do not require a fixed size of the group of workers.

| Scenario | What must be observed |
|---|---|
| One class by the author | With only a subclass of `VirtualDatasetWorker`, direct creation, registration by name and a compatible client wrapper lead to one dataset. Two configurations of the same type do not exchange parameters. Planning needs no instance of the worker. |
| Two clients and one gap | Two processes find `[100, 199]` before the first assignment. With the default division and without a failure, there is one planning and one call of `_retrieve_range`. Both read the whole result. This is repeated with different aliases, with a delayed coverage check and with B arriving exactly at the publication. |
| Repeated request or lost answer | A repeated command for the same attempt causes no new retrieval. After losing a worker, a repetition is permitted once it is reconciled. A late result of an old attempt does not duplicate the records. |
| Simultaneous first access | Two independent clients find one coordinator. A second client during the planning shares what is reserved. With entirely finished history, neither `split_range` nor `_retrieve_range` is called. |
| Two gaps of §2.5 | There are two calls to divide and, without a crash, two retrievals by default or four with the method shown. One large continuous interval gives one retrieval by default. |
| Boundaries | A single and a maximal key, a group of equal keys and keys without an arithmetic successor give the same records and order as one read. A reversed request is refused in the same way with an empty and with a full cache. |
| Invalid answer | An error in the method, an empty list, a reversed or foreign interval, parts out of order, a hole, an overlap and adjacency that cannot be proven are reported to those who wait. For the gap concerned, no retrieval has started, no reservation is left and no coverage is stored. |
| Only one `VirtualStream` | With `cache` and `to_dataset`, the method of the given stream is used exactly once for every new gap. The ready-made worker reads the original stream without turning to its own cache. |
| The three readers of §4.3 | With the explicit division and enough resources, the three parts can run in three different instances. Without a crash, there are three calls of `_retrieve_range` with this division and two by default. |
| Reuse | Twelve independent parts on three executors give the same result and positions as one sequential enumeration. No state is carried over from an unrelated task. |
| Reading while a task is unfinished | With one task and a first confirmed subinterval, reading it can start while `ensure_data` is still waiting. An incomplete group at the boundary of a batch does not finish the key. |
| Dependent interval | Without an independent initial state, the second part waits for the first. With a valid checkpoint, the two can run in parallel. |
| Four finished out of six | The finished parts can be published together before the others, without a second timer. A request between the upload and the confirmation causes no second retrieval. |
| Lost attempt | When a whole part is repeated, there is a new attempt without a new division. After the partial success of §4.5, only `[250, 299]` is planned. The late answer of the first attempt is not accepted. |
| Change of coordinator | An accepted file without a publication and a publication with a lost answer are told apart by the log. The new generation continues the renewed requests, and the old one cannot write after it. |
| Cancellation and release | When one client leaves, the tasks that another needs are kept. On the last cancellation, unnecessary work stops. After a normal end, the resources are released. |
| History and live input | For two subscribers of one partition, there is one `_retrieve_live` in force. Only intervals of history with a known end are divided. Changing the live worker lets no outdated deliveries through. |
| Limited resources | With a slow Delta or a slow reader, the amount of waiting data is limited. An input dependency can make progress even when there are few free workers. |

### 7.4. Publishing and background maintenance

The checks record the values that were set. Suitable sizes and times can be chosen for each check.
The logical results and the reasons for publishing are compared.

| Scenario | Expected result |
|---|---|
| Size, time and end | With proven completeness, the first condition of §2.6 that applies triggers a publication. When the size and the deadline are reached together, there is one publication of the section concerned. |
| Different schemas and representations | With the same number of rows, wide records can reach the target earlier. Fed in by rows, as a table or in different batches, the same data gives the same order, values and coverage. |
| Estimate and final size | A finished row group is counted only once. A smaller or larger final file stays valid. With two estimates of 8 MiB each for different files and a target of 16 MiB, the threshold is not reached yet. |
| Memory with high compression | Many open files and slow uploads are checked. Finishing a row group releases buffers without a premature confirmation. A single row above the target is kept whole if there are enough resources. |
| Pause or sparse input | Without progress, there are no empty transactions. A section that is proven to be empty is stored once. One finished row is submitted when the deadline passes, without a following event. |
| Unfinished key | When the size is reached or the deadline has passed, the first proven boundary leads to a write without a second wait. After a crash with only some of the files of one key uploaded, there is no partial coverage. After the recovery, the group is read whole and once. |
| History and live at the same time | The two workers use the same settings of the dataset. When one finishes, the timer of the other is not reset. Early live delivery does not wait for Delta. |
| Several publications of one task | After the first publication, the answer to the second is lost. After the reconciliation, there is one logical copy of every record, and only the missing remainder is assigned. |
| Independent enumerations | Two reading speeds, a missed or repeated notice and a publication exactly at the moment of joining lead to no gap. The coordinator does not collect positions after rows are read. |
| Change of the target | On a change from 16 to 32 MiB, the next assignment and the next `OPTIMIZE` use 32 MiB. A file of 12 MiB now counts as small, a file of 16 MiB is not counted. Reading and repeating a task keep the positions and the data. |
| Number and age as in §5.5 | With enough compatible files, the first criterion that is reached triggers one cycle. A single file, a second file after the deadline, different partitions and a deadline that passes after a restart without new input are also checked. |
| Working together | New records arrive during `OPTIMIZE`. They are kept. An old and a new reader get the same logical content for the common unchanged history and continue from the same positions. |
| Safe cleaning | After an error in `OPTIMIZE`, nothing is deleted. After a successful replacement, `VACUUM` is checked before and after the deadline, with a protected old version and with an unsettled transaction. Only the eligible files are deleted. |

### 7.5. Checks of the catalog

| Case | Expected result |
|---|---|
| Only a definition | The family is present in `list_datasets`. There is no stored dataset. Looking at the metadata creates no actor, no table and no connection to the source. |
| Two processes | After the first publication and the writing of the descriptor, the second process finds the dataset without a local cache and without Ray. Without a producer, it reads what is ready with a suitable schema. Filling requires compatible code. |
| Aliases and versions | Equal typed parameters through different names lead to one dataset. Two versions are different. Registrations in the reverse order give the same resolution or the same explicit conflict. |
| Searching | With an unchanged catalog of several pages, all matches are returned once each as `VirtualDataset`. An unavailable page, the isolation of rights and direct access without listing are checked. |
| Empty section or gap | The example of §2.7 is checked before and after the filling, on a fixed version and with a gap in only one partition. The check does not change the data, the subscriptions or the assignments. |
| Crash at the first publication | Files that are only uploaded are not listed. After a crash following the confirmation in Delta, the dataset can be read by its identity. Restoring the catalog adds it once, also for a first coverage without rows. |
| Recovery | After the index is lost, and after `OPTIMIZE` and a permitted `VACUUM`, the descriptors are obtained from the current tables. An outdated descriptor does not open a foreign table at the same address. |
| Live input | Support for live mode, an active producer, a missing assignment and an unreachable coordinator are checked separately. Looking does not start a stream. |

### 7.6. Observation and measurements

For every request, the partition, what is ready and what is shared, the free intervals, the
boundaries from `split_range` and the reason why a part is waiting can be followed. Every part leads
to the generation, the attempt, the instance and the confirmed version. The calls to divide and to
retrieve, the active workers, the finished unpublished parts, the files in a transaction and the
rejected answers are counted separately. This shows whether the waiting is in the planning, the
source, the execution, the upload or the publishing.

For every submission for publication, the reason and the confirmed boundaries are recorded. For a
file, the target that was set, the last estimate and the actual size are compared. The volume of the
input, the peak memory, the pending uploads and the size of the files in one transaction are
measured separately.

`VirtualDataset.status()` shows these values in the same way for local execution and on Ray. Times
are in seconds, sizes in bytes.

| Field | Content |
|---|---|
| `writing` | The number of active writers, the memory now, the highest memory of a single writer and the closed files that wait for upload, with their size. It is also updated during an upload. |
| `requests[].first_ready_seconds`, `first_ready_seconds` | The time to the first finished subinterval, for a current request and for the last request. |
| `parts[].writer` | The same values and the volume of the input for one attempt. |
| `submissions` | The last 64 submissions with the reasons, the confirmed boundaries and the version. A missing version means a refused publication. For every file, the target, the last estimate and the actual size are given. |
| `submissions[].*_seconds` | Separately, the wait for proof (`proof_wait`), for the size or the deadline (`limit_wait`), the upload (`upload`), the wait for the right to publish (`publish_wait`) and the publication itself (`publish`). |
| `last_transaction` | The operation, the version, the number and size of the files in the last transaction and the time to confirm it. |
| `counters` | Totals of the input, of what was written, of the reasons and of the times since the executor was created. The input is everything that the sources have yielded, both from history and live. |
| `live` | The input of the current capture in rows and bytes, also for records without room in the journal (`overflows`) and for late ones. The volume in memory and in the journal, the position of every source, how far it is published, interruptions and gaps. |

For an interrupted attempt or a source on Ray, the input is counted up to its last report.

Under sustained load, the input and the output in rows and bytes per second, the volume in memory
and in the journal, the growth of the queue and the catching up after a peak are measured. The time
to the first finished subinterval, the wait for the size, the deadline or the proof of completeness,
the upload, the transaction and the time to the first result read are recorded separately. A client
of history can measure its own progress locally. For live input, the lag, the interruptions and the
last confirmed position are followed.

For the catalog, the time from the first publication to the appearance in the list and the number of
requests for pages and descriptors, with and without a cache, are measured. Conflicts and restored
descriptors are recorded. Reading a known dataset directly must make zero requests to the catalog of
stored datasets.

For every maintenance cycle, the reason for starting or postponing, the version of the table, the
number and size of the files before and after the compaction, the rewritten bytes, the freed space
and the next deadline can be seen. Long and short reads and the effect on the current writing are
compared.

When executors are compared, the environment, the versions, the inputs and the initial state are
recorded. The time in the function itself, the conversion of data, the transfer and the waiting are
compared separately. For embedded execution, the reference is a direct call of the same Rust code.
The distribution of the latency, the maximum and the number of missed deadlines under a
representative load are needed. The application sets the requirements for particular times.
