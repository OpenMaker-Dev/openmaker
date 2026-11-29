# A commit's records through the operations' transaction

Baseline: `main` at `5ca7b1d33`, with the measurement harness
(`engine::commit_timings`, at `267e5b7c5`, which adds a test hook and nothing
else). Changed: the branch of
[#1239](https://github.com/OpenMaker-Dev/openmaker/issues/1239), at the commit
that moved a commit's records onto the transaction (`e3cf4d630`, "move": every
index a commit changes is counted whole, in one walk, on each commit) and with
each index's counts kept by version (the head, "kept counts": a commit adds
its own changes to them, docs/server-storage.md 5, "The kept counts").
Measured 2026-11-29.

The question is what a commit costs inside the file engine, under the file's
write lock, once its records, record lists, index entries and counts are read
and written through the transaction rather than in place in the store's tree.

## Reproduce

```sh
cargo test --release --locked -j 4 -p om-server --lib --test view_timings --no-run
LIB=target/release/build/om-server/<hash>/out/om_server-<hash>
VT=target/release/build/om-server/<hash>/out/view_timings-<hash>
step() {  # $1: a or b
  dir=$1; shift
  systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0 \
    env OM_TIMING_FILE=$PWD/target/m/$dir/Tasks.fmp12 "$@" \
    "$VT" --ignored --nocapture --exact engines
}
commits() {
  systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0 \
    env OM_COMMIT_FILE=$PWD/target/m/$1/Tasks.fmp12 OM_COMMIT_RUNS=5 \
    "$LIB" --ignored --nocapture --exact engine::commit_timings::commit_timings
}
step a OM_TIMING_STEP=generate OM_TIMING_RECORDS=200000
step a OM_TIMING_STEP=index
commits a   # three times
step b OM_TIMING_STEP=generate OM_TIMING_RECORDS=1000000
step b OM_TIMING_STEP=index
commits b   # three times
rm -rf target/m
```

Each build ran the same harness on the same two files; the files the head's
build generated and indexed were byte for byte those of the baseline's.

## Method

- **The files** are those `tests/view_timings.rs`'s `engines` step generates
  and indexes ([store-engine-file.md](store-engine-file.md), "Hosting on the
  store engine"): the Tasks fixture with one table of 200,000 or 1,000,000
  records, eight 64-byte text cells each, Creator holding `Admin` in nine
  records of ten, and the value indexes of Name (a key for each record:
  200,000 and 1,000,000 keys) and Creator (20,001 and 100,001 keys) stored:
  131.2 MB and 655.8 MB.
- **The harness** loads a file as the file engine does (`Store::load`) and
  runs op70 commits through `engine::run` with Admin's privilege set, each
  timed from the operation's start until the save would write the file: the
  operation, the derived state settled and the accounts followed, and, on
  `main`, the record list, sweeps and counts its save wrote before the file
  (through the test hook). Nothing is saved; each commit is kept in memory,
  as a saved one is. One warm-up and five timed commits of each kind, each
  on a record of its own: one record's Name changed, one new record (its id
  reserved first, untimed), one record deleted. The warm-up of the edits is
  the first commit after the load, which checks Name's index against every
  record; that of the deletions checks Creator's. After the commits the
  harness prints a SHA-256 of the whole tree they left (every node in key
  order with its depth, key, kind and value), which was the same for the
  three builds: `03553acf…` for the first file, `e82d7a6b…` for the second.
- **The machine:** an Intel Xeon Gold 6134 (16 threads) virtual machine with
  50 GB of memory, shared with other work (load average 1.1 to 2.2 during the
  runs); release builds of Rust 1.100.1, one run at a time, under an 8 GB cap.

## Results

Medians of five commits, one per run, three runs each, in ms:

| | `main` | Move | Kept counts |
|---|---:|---:|---:|
| **200,000 records** | | | |
| One record's Name changed | 12.96, 12.53, 12.52 | 24.06, 25.83, 23.34 | 0.93, 0.95, 0.94 |
| One new record | 14.51, 14.09, 14.07 | 26.89, 29.32, 26.07 | 1.27, 1.35, 1.28 |
| One record deleted | 16.47, 15.82, 15.87 | 28.75, 31.62, 28.26 | 2.76, 2.95, 2.88 |
| First edit after the load (checks Name's index) | 727, 741, 711 | 711, 734, 688 | 702, 751, 675 |
| First deletion (checks Creator's index) | 271, 265, 254 | 267, 291, 254 | 241, 258, 238 |
| **1,000,000 records** | | | |
| One record's Name changed | 60.44, 60.69, 61.52 | 134.96, 119.07, 136.36 | 7.84, 7.63, 6.82 |
| One new record | 67.00, 67.20, 68.06 | 149.22, 131.34, 150.68 | 6.49, 6.65, 6.64 |
| One record deleted | 68.46, 68.60, 69.70 | 151.05, 137.91, 152.81 | 8.22, 7.83, 8.01 |
| First edit after the load (checks Name's index) | 3,475, 3,491, 3,498 | 3,722, 3,477, 3,830 | 3,828, 3,613, 3,499 |
| First deletion (checks Creator's index) | 1,247, 1,257, 1,261 | 1,463, 1,410, 1,476 | 1,335, 1,309, 1,194 |

On `main`, recounting Name's index (every entry's records) was 54.6 ms of a
61 ms edit at 1,000,000 records and Creator's 7.5 ms; moving the record
between index keys about 5 ms, and the record list 2 ms (a throwaway
instrumented build). With the counts kept, a commit counts an index whole
only when the version does not know its counts: the first new record after
the load (21.5 to 22.3 ms at 1,000,000 records) walks Creator's index, which
no check had counted; the first edit's check of Name's index counts it on
its way.

## The reads behind it

A whole pass over an index, at 1,000,000 records (release, the file engine's
tree, a throwaway timing): Name's index read whole, as `main` did, 59.5 ms;
one walk of it (`View::walk`) 122 ms; listing its keys and reading each entry
by its key (`om_query::upkeep::entries`) 624 ms. Creator's: 7.6, 13 and 60 ms.
So a commit reads every whole index in one walk, and only when it must.

## Limits

One table, two value indexes, one record a commit, on the file engine. Not
measured: a commit of many records (each moves its own entries, and the
record list and counts are written once a commit, as before), a commit on a
disagreeing index (a sweep walks the index once a commit, as `main` read it
whole), and the store engine, which takes no commit yet. The first edit after
a load compares Name's index with one built from the records in a walk rather
than over the index read whole; its time is within the spread of the runs
above. The debug builds' checking transaction now checks every commit's
writes: `cargo test -p om-server` took 1 min 20 s against 1 min 4 s
(the session tests, whose script deletes 50,100 records in one commit, 37 s
against 23 s).
