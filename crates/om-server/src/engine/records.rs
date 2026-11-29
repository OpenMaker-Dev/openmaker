//! A commit's record writes (op70, `writes::commit`, and a server script's
//! commit, `writes::commit_records`) through the operations' transaction
//! (docs/server-storage.md 5, "Moving the other readers", item 5;
//! write-path.md 5): each record read and written whole; the table's
//! stored indexes kept current where they agree with its records, a
//! record moved between the entries its old and new values key, read and
//! written by key; once at the commit's end, each table's record list
//! `[T, 0d]`, the sweeps of the indexes that do not agree, and the counts
//! of each index the commit changed; and a server script's container data
//! stored, counted and released through the library's rules. Everything
//! is read through the transaction and changed with its writes, the
//! record list, records and indexes in its upkeep
//! ([`Transaction::upkeep`]), which keeps the verified-index marks and
//! says them ([`Transaction::mark_index`]).
//!
//! A read that fails is returned, for the commit to answer (a read of the
//! file engine's tree never fails).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::time::Instant;

use log::{debug, warn};
use om_hbam::slot::be_uint;
use om_hbam::writer::{holds_value, unwritable, Unwritable};
use om_hbam::{serial, DataType, OwnedNode, RidList};

use super::transaction::Transaction;
use super::view::{Direction, View, NO_LIMIT};
use crate::derived::{self, counts_key, field_texts, Derived, ENGLISH};
use crate::library::{self, BinaryData, Stored, LIBRARY};
use crate::store::{describe, describe_value, keys, member_key, plain_entry, IndexId};

/// A read of the commit, failed: a read of the file, or a listing whose
/// source broke its contract.
pub(crate) type Read<T> = Result<T, om_hbam::Error>;

/// An index whose counts leaf is due: table, field, index and counts keys.
type Recount = (Vec<u8>, Vec<u8>, u8, u8);

/// One index a record write changes: the field, the index (value 0, word
/// 1), and the record's entries in it before and after.
type Reindex = (Vec<u8>, u8, BTreeSet<Vec<u8>>, BTreeSet<Vec<u8>>);

/// What a commit's record writes keep until its end ([`Self::finish`]):
/// each table's record list is written once per commit, and each changed
/// index's counts, not once per record.
#[derive(Default)]
pub(crate) struct RecordWrites {
    /// Per table, the record ids the commit added to and removed from its
    /// record list `[T, 0d]`.
    ids: BTreeMap<Vec<u8>, (Vec<u64>, Vec<u64>)>,
    /// The indexes whose counts the commit's records changed.
    recount: BTreeSet<Recount>,
    /// Per index that disagrees with the current rules, the records the
    /// commit changed or deleted in it and the keys each keeps: at the
    /// commit's end they leave every other entry ([`sweep_index`]).
    sweep: BTreeMap<IndexId, BTreeMap<u64, BTreeSet<Vec<u8>>>>,
    /// Container names of deleted script records, by table. Their releases
    /// are checked once all the commit's record changes are in the tree.
    deleted_container_refs: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, i32>>,
}

/// The entries of the index at `path` under `keys` (`None` where it has
/// none), each read by its key (`om_query::upkeep::entries_at`).
fn entries_at(
    view: &dyn View,
    path: &[&[u8]],
    keys: impl IntoIterator<Item = Vec<u8>>,
) -> Read<BTreeMap<Vec<u8>, Option<OwnedNode>>> {
    let keys: Vec<Vec<u8>> = keys.into_iter().collect();
    Ok(match crate::connection::ViewListing::of(view, path)? {
        Some(om_query::Children::Listed(listing)) => {
            om_query::upkeep::entries_at(listing.as_ref(), keys.iter().map(Vec::as_slice))?
                .into_iter()
                .map(|(key, entry)| (key, entry.map(Cow::into_owned)))
                .collect()
        }
        Some(om_query::Children::Whole(node)) => keys
            .into_iter()
            .map(|key| {
                let entry = node.child(&key).cloned();
                (key, entry)
            })
            .collect(),
        None => keys.into_iter().map(|key| (key, None)).collect(),
    })
}

/// Each entry of the index at `path`, in key order, with the record-id
/// runs below it, read in one walk of the index (`View::walk`), which on
/// the file engine costs about twice reading the index whole and a fifth of
/// listing its keys and reading each entry by key (docs/server-storage.md
/// 5, "Moving the other readers"). A run with nodes below it is given one
/// empty child, which no run has: the entry is then not plain
/// ([`plain_entry`]), and decodes as it does whole (`RidList::from_owned`
/// reads its runs' keys and values only).
fn walked_entries<'v>(
    view: &'v dyn View,
    path: &[&[u8]],
) -> impl Iterator<Item = Read<OwnedNode>> + 'v {
    let mut walk = view.walk(path).peekable();
    let mut failed = false;
    std::iter::from_fn(move || {
        if failed {
            return None;
        }
        loop {
            let step = match walk.next()? {
                Ok(step) => step,
                Err(error) => {
                    failed = true;
                    return Some(Err(error.into()));
                }
            };
            // The index node itself.
            if step.depth != 1 {
                continue;
            }
            let mut entry = OwnedNode {
                segment: step.segment.into_owned(),
                value: step.head.value.map(Cow::into_owned),
                push: step.head.list,
                children: Vec::new(),
            };
            loop {
                match walk.peek() {
                    Some(Ok(next)) if next.depth >= 2 => {}
                    Some(Err(_)) => {
                        let Some(Err(error)) = walk.next() else {
                            unreachable!("the step looked at")
                        };
                        failed = true;
                        return Some(Err(error.into()));
                    }
                    _ => break,
                }
                let Some(Ok(step)) = walk.next() else {
                    unreachable!("the step looked at")
                };
                if step.depth == 2 {
                    entry.children.push(OwnedNode {
                        segment: step.segment.into_owned(),
                        value: step.head.value.map(Cow::into_owned),
                        push: step.head.list,
                        children: Vec::new(),
                    });
                } else if let Some(run) = entry.children.last_mut() {
                    if run.children.is_empty() {
                        run.children.push(OwnedNode::default());
                    }
                }
            }
            return Some(Ok(entry));
        }
    })
}

/// Whether the node at `path` has a child.
fn has_children(view: &dyn View, path: &[&[u8]]) -> Read<bool> {
    let mut page = Vec::new();
    view.children_page(path, Bound::Unbounded, Direction::Forward, 1, &mut page)?;
    Ok(!page.is_empty())
}

impl RecordWrites {
    /// Write record `id` of `table` (`None` deletes it) within the commit:
    /// the record, read whole as it was, written whole as a list named by
    /// its id; its moves between the keys of the table's indexes. A write
    /// the tree cannot take as it is ([`record_refusal`]) writes nothing of
    /// the record and refuses the commit ([`Transaction::refuse`]), which
    /// the engine then takes back whole.
    pub(crate) fn write(
        &mut self,
        tx: &mut Transaction<'_>,
        table: &[u8],
        id: u64,
        record: Option<OwnedNode>,
    ) -> Read<()> {
        tx.begin_commit();
        let segment = serial::encode(id);
        let path: [&[u8]; 3] = [table, &[keys::RECORDS], &segment];
        let old = tx.subtree(&path, NO_LIMIT)?.map(Cow::into_owned);
        let (existed, exists) = (old.is_some(), record.is_some());
        let put = tx.upkeep(|tx| self.put_record(tx, table, id, old.as_ref(), record))?;
        if let Err(reason) = put {
            tx.refuse(reason);
            return Ok(());
        }
        let ids = self.ids.entry(table.to_vec()).or_default();
        match (existed, exists) {
            (false, true) => ids.0.push(id),
            (true, false) => ids.1.push(id),
            _ => {}
        }
        #[cfg(test)]
        if super::transaction::PANIC_WRITING_RECORDS.with(std::cell::Cell::get) {
            panic!("a test's panic after writing a record");
        }
        Ok(())
    }

    /// Store `record` (or remove it) as record `id` of `table`, `old` as it
    /// was, moving it between the keys of the table's indexes; the indexes
    /// whose counts are then due go into `recount`. A record that existed
    /// leaves the entries of an index that disagrees with the current
    /// rules ([`index_agrees`]) other than the ones its new value gives,
    /// when the commit finishes ([`sweep_index`]). A write the tree cannot
    /// take as it is ([`record_refusal`]) changes nothing and returns why.
    fn put_record(
        &mut self,
        tx: &mut Transaction<'_>,
        table: &[u8],
        id: u64,
        old: Option<&OwnedNode>,
        record: Option<OwnedNode>,
    ) -> Read<Result<(), String>> {
        let segment = serial::encode(id);
        let derived = tx.derived();
        let mut unaccounted = Vec::new();
        let plan = match reindex_plan(
            tx,
            &derived,
            table,
            id,
            old,
            record.as_ref(),
            &self.recount,
            &mut unaccounted,
        )? {
            Ok(plan) => plan,
            Err(reason) => return Ok(Err(reason)),
        };
        if let Some(reason) = record_refusal(tx, table, &segment, record.as_ref(), &plan)? {
            return Ok(Err(reason));
        }
        let mut sweeps = Vec::new();
        for (field, index, before, after) in plan {
            if old.is_some() && !index_agrees(tx, table, &field, index)? {
                sweeps.push((field.clone(), index, after.clone()));
            }
            if move_record(tx, table, &field, index, id, &before, &after)? {
                self.recount
                    .insert((table.to_vec(), field, index, counts_key(index)));
            }
        }
        // A value the current rules key to nothing makes its index disagree
        // with them (`derived::record_keys`): with the record holding it,
        // the check would find so, whatever it found before this write, so
        // the mark says so and the next edit sweeps without checking the
        // index whole again. A later write that changes the value back
        // leaves the mark stale, which costs only a sweep that changes
        // nothing (the checking transaction checks only the marks that say
        // an index agrees).
        for (field, index) in unaccounted {
            let id: IndexId = (table.to_vec(), field, index);
            if tx.derived().marks().get(&id) != Some(&false) {
                tx.mark_index(id, false);
            }
        }
        for (field, index, after) in sweeps {
            self.sweep
                .entry((table.to_vec(), field, index))
                .or_default()
                .insert(id, after);
        }
        let path = vec![table.to_vec(), vec![keys::RECORDS], segment];
        let written = match record {
            Some(record) => tx.replace_counted(
                path,
                OwnedNode {
                    push: true,
                    ..record
                },
            ),
            None => tx.remove(path),
        };
        // Not reached: `record_refusal` checked what the put checks.
        if let Err(reason) = written {
            tx.refuse(reason);
        }
        Ok(Ok(()))
    }

    /// The bookkeeping a commit does once, at its end, after every record:
    /// each table's record list with the ids it added and removed
    /// ([`update_record_ids`]), the sweeps of the indexes that disagree
    /// ([`sweep_index`]), and each changed index's counts
    /// ([`recount_index`]).
    pub(crate) fn finish(&mut self, tx: &mut Transaction<'_>) -> Read<()> {
        tx.upkeep(|tx| {
            for (table, (added, removed)) in std::mem::take(&mut self.ids) {
                update_record_ids(tx, &table, added, removed)?;
            }
            for ((table, field, kind), records) in std::mem::take(&mut self.sweep) {
                sweep_index(tx, &mut self.recount, (&table, &field, kind), &records)?;
            }
            for (table, field, index, counts) in std::mem::take(&mut self.recount) {
                recount_index(tx, &table, &field, index, counts)?;
            }
            Ok(())
        })
    }

    /// Within a commit of a server script's record of `table`, count its
    /// container references as FileMaker Pro's op87 counts a client's
    /// (containers.md 5.1): a value the record holds now and did not
    /// before (one Duplicate Record copied) takes a reference (+1), one it
    /// held and no longer does (the record is deleted, 7.3) releases it
    /// (-1, deleting the member at 0). `old` is the record as stored,
    /// `new` as it will be (`None`: absent). Without the +1 two records
    /// share a member counted once and the first released deletes the
    /// other's data; without the -1 a deleted record's data stays behind.
    /// `counted` names the references of `new` that
    /// [`Self::store_container`] already counted. A deleted record's
    /// references are released at the commit's end
    /// ([`Self::release_deleted_record_containers`]).
    pub(crate) fn count_containers(
        &mut self,
        tx: &mut Transaction<'_>,
        table: &[u8],
        old: Option<&OwnedNode>,
        new: Option<&OwnedNode>,
        counted: &[Vec<u8>],
    ) -> Read<()> {
        tx.begin_commit();
        let derived = tx.derived();
        if new.is_none() {
            for cell in old.iter().flat_map(|r| &r.children) {
                if derived.container_cell(table, &cell.segment) {
                    if let Some(member) = member_key(cell) {
                        let count = self
                            .deleted_container_refs
                            .entry(table.to_vec())
                            .or_default()
                            .entry(member)
                            .or_default();
                        *count = count.saturating_add(1);
                    }
                }
            }
            return Ok(());
        }
        let mut deltas: BTreeMap<Vec<u8>, i32> = BTreeMap::new();
        for member in counted {
            *deltas.entry(member.clone()).or_default() -= 1;
        }
        for (record, delta) in [(old, -1), (new, 1)] {
            for cell in record.iter().flat_map(|r| &r.children) {
                if derived.container_cell(table, &cell.segment) {
                    if let Some(member) = member_key(cell) {
                        *deltas.entry(member).or_default() += delta;
                    }
                }
            }
        }
        adjust_container_counts(tx, table, deltas)
    }

    /// Release the references the commit's deleted records held, once all
    /// its record changes are in the tree: a name another record or a
    /// global value still holds keeps the reference its text needs
    /// ([`naming_cells`], [`guarded_container_release`]), as retained text
    /// from a converted field can name a member without a counted
    /// reference.
    pub(crate) fn release_deleted_record_containers(
        &mut self,
        tx: &mut Transaction<'_>,
    ) -> Read<()> {
        tx.begin_commit();
        for (table, removed) in std::mem::take(&mut self.deleted_container_refs) {
            let derived = tx.derived();
            let naming = naming_cells(tx, &derived, &table)?;
            let mut deltas = BTreeMap::new();
            for (member, removed) in removed {
                let surviving = naming.get(&member).copied().unwrap_or_default();
                let release = guarded_container_release(
                    tx, &derived, &table, &member, 0, surviving, removed,
                )?;
                deltas.insert(member, -release);
            }
            adjust_container_counts(tx, &table, deltas)?;
        }
        Ok(())
    }

    /// Store container data a server script set into a field of a record
    /// of `table` in the table's library, within the commit (containers.md
    /// 3.4, as op88 stores a client's upload, through the library's rules,
    /// `library::store_changes`): a member that already holds the data
    /// counts one more reference, otherwise a new member holds it with
    /// count 1, the library made on first use. Returns the member; the
    /// reference is counted, for [`Self::count_containers`]. A new member's
    /// unique id comes from `unique_id`. A store the library's rules refuse
    /// refuses the commit, as any refused write of it.
    pub(crate) fn store_container(
        &mut self,
        tx: &mut Transaction<'_>,
        table: &[u8],
        data: BinaryData,
        unique_id: &mut dyn FnMut() -> [u8; 16],
    ) -> Read<Vec<u8>> {
        tx.begin_commit();
        let path: [&[u8]; 2] = [table, &[LIBRARY]];
        let decided = {
            let view: &dyn View = tx;
            match library::refusal(view, &path, Some(&data), None)? {
                Some(reason) => Err(reason),
                None => {
                    let library = library::At { view, path: &path };
                    let plan = library::plan(&library, &data.md5)?;
                    library::store_changes(&library, data, &plan, unique_id)?
                        .ok_or_else(|| "a library counter cannot advance".to_string())
                }
            }
        };
        match decided {
            Ok((stored, changes)) => {
                crate::containers::write(tx, &path, changes);
                Ok(match stored {
                    Stored::New(member) | Stored::Existing(member) => member,
                })
            }
            Err(reason) => {
                tx.refuse(reason);
                Ok(Vec::new())
            }
        }
    }

    /// After Delete All Records or Truncate Table, within their commit: a
    /// table left without records loses its whole library `[T, 1f]`, header
    /// and orphans included, as on FileMaker Server's engine (script oracle
    /// s34-containers-release; record by record its header stays, 5.3).
    /// Returns whether it did, the library's thumbnails forgotten once the
    /// commit is stored.
    pub(crate) fn drop_emptied_library(
        &mut self,
        tx: &mut Transaction<'_>,
        table: &[u8],
    ) -> Read<bool> {
        tx.begin_commit();
        let records: [&[u8]; 2] = [table, &[keys::RECORDS]];
        let library: [&[u8]; 2] = [table, &[LIBRARY]];
        let empty = tx.node(&records)?.is_none() || !has_children(tx, &records)?;
        if !empty || tx.node(&library)?.is_none() {
            return Ok(false);
        }
        let path = vec![table.to_vec(), vec![LIBRARY]];
        if let Err(reason) = tx.remove(path.clone()) {
            tx.refuse(reason);
        }
        tx.emptied_libraries.push(path);
        Ok(true)
    }
}

/// The index changes a write of record `id` of `table` from `old` to
/// `new` makes: for every indexed field of `table` whose entries or
/// stored value differ, or every one when the record is created or
/// deleted (write-path.md 5.5), the field, the index, and the record's
/// entries before and after. Which fields have which indexes is read from
/// the heads of `[T, 01, F]`'s children. An index the commit already
/// changed (`pending`) counts as present though its last key went. A
/// planned index whose keys do not move still lets [`RecordWrites`] sweep
/// the record's entries another rule wrote. Refused, saying why, when it
/// would change the text of a field indexed in a language whose keys this
/// server does not build (`Derived::text_keys`): a new or deleted record
/// with text there, or another text. English keys there would not be
/// FileMaker's, and finds would miss the record (#159).
#[allow(clippy::too_many_arguments)]
fn reindex_plan(
    view: &dyn View,
    derived: &Derived,
    table: &[u8],
    id: u64,
    old: Option<&OwnedNode>,
    new: Option<&OwnedNode>,
    pending: &BTreeSet<Recount>,
    unaccounted: &mut Vec<(Vec<u8>, u8)>,
) -> Read<Result<Vec<Reindex>, String>> {
    let mut plan = Vec::new();
    let Some(definition) = be_uint(table).and_then(|t| derived.catalog().table(t)) else {
        return Ok(Ok(plan));
    };
    // Per field: whether it has a value index and a word index.
    let mut present: BTreeMap<Vec<u8>, (bool, bool)> = BTreeMap::new();
    let indexes: [&[u8]; 2] = [table, &[keys::INDEXES]];
    for field in view.children(&indexes, Bound::Unbounded, Direction::Forward) {
        let field = field?.segment.into_owned();
        let at: [&[u8]; 3] = [table, &[keys::INDEXES], &field];
        let mut kinds = (false, false);
        for child in view.children(&at, Bound::Unbounded, Direction::Forward) {
            match child?.segment.as_ref() {
                [keys::VALUE_INDEX | keys::VALUE_COUNTS] => kinds.0 = true,
                [keys::WORD_INDEX | keys::WORD_COUNTS] => kinds.1 = true,
                _ => {}
            }
        }
        let present = present.entry(field).or_default();
        present.0 |= kinds.0;
        present.1 |= kinds.1;
    }
    for (_, field, index, _) in pending.iter().filter(|(t, ..)| t.as_slice() == table) {
        let kinds = present.entry(field.clone()).or_default();
        kinds.0 |= *index == keys::VALUE_INDEX;
        kinds.1 |= *index == keys::WORD_INDEX;
    }
    let mut work = Vec::new();
    for (segment, (value, word)) in present {
        let Some(field) = be_uint(&segment).and_then(|f| definition.field(f)) else {
            continue;
        };
        let word = word && field.data_type == DataType::Text;
        work.push((segment, field.data_type, value, word));
    }
    let changes = old.is_some() != new.is_some();
    for (field, data_type, value, word) in work {
        let repetitions = derived.repetitions(table, &field);
        let texts = |record: Option<&OwnedNode>| {
            record
                .map(|r| field_texts(r, &field, repetitions))
                .unwrap_or_default()
        };
        let (old_texts, new_texts) = (texts(old), texts(new));
        let form = match derived.text_keys(table, &field) {
            Some(form) => form,
            None if data_type != DataType::Text => ENGLISH,
            None => {
                let held = |texts: &[String]| texts.iter().any(|t| !t.is_empty());
                if old_texts != new_texts && (held(&old_texts) || held(&new_texts)) {
                    return Ok(Err(format!(
                        "record {id} would change the text of field {field:02x?}, indexed \
                         in a language whose keys OpenMaker does not build (#1279)"
                    )));
                }
                ENGLISH
            }
        };
        // The keys and whether they account for the value, as the check
        // of the index finds them (`derived::record_keys`).
        let keys_of = |kind: u8, record: Option<&OwnedNode>, texts: &[String]| match record {
            None => (BTreeSet::new(), true),
            Some(_) => derived::record_keys(kind, data_type, texts, derived.reading(), form),
        };
        if value {
            let (before, _) = keys_of(keys::VALUE_INDEX, old, &old_texts);
            let (after, accounted) = keys_of(keys::VALUE_INDEX, new, &new_texts);
            if !accounted {
                warn!("no index key for {data_type:?} value {new_texts:?}; record {id} is left out of the index");
                unaccounted.push((field.clone(), keys::VALUE_INDEX));
            }
            if before != after || old_texts != new_texts || changes {
                plan.push((field.clone(), keys::VALUE_INDEX, before, after));
            }
        }
        if word {
            let (before, after) = (
                keys_of(keys::WORD_INDEX, old, &old_texts).0,
                keys_of(keys::WORD_INDEX, new, &new_texts).0,
            );
            if before != after || old_texts != new_texts || changes {
                plan.push((field.clone(), keys::WORD_INDEX, before, after));
            }
        }
    }
    Ok(Ok(plan))
}

/// Why a write of `record` (or its deletion) as `[T, 05, segment]`, with
/// the index changes `plan`, would change something it does not name:
/// a node it writes through or into that holds a value
/// (`derived::value_on_path`; the table, the record list and records, an
/// index the write changes, an index entry it adds the record to or takes
/// it from), or a record the file cannot hold there
/// (`om_hbam::writer::put_refusals`, read through the view). `None` when
/// the write is safe.
fn record_refusal(
    view: &dyn View,
    table: &[u8],
    segment: &[u8],
    record: Option<&OwnedNode>,
    plan: &[Reindex],
) -> Read<Option<String>> {
    let parents: [&[u8]; 2] = [table, &[keys::RECORDS]];
    if let Some(record) = record {
        // As the record is put: named by its id, a list.
        let renamed;
        let placed = if record.segment == segment && record.push {
            record
        } else {
            renamed = OwnedNode {
                segment: segment.to_vec(),
                push: true,
                ..record.clone()
            };
            &renamed
        };
        if let Some(path) = derived::value_on_path(view, &parents)? {
            return Ok(Some(describe(&[Unwritable {
                path,
                reason: "a value cannot become a list",
            }])));
        }
        let refused = unwritable(&parents, placed, 3);
        if !refused.is_empty() {
            return Ok(Some(describe(&refused)));
        }
    } else if let Some(path) = derived::value_on_path(view, &parents)? {
        return Ok(Some(describe_value(&path)));
    }
    for (field, index, before, after) in plan {
        let path: [&[u8]; 4] = [table, &[keys::INDEXES], field, &[*index]];
        if let Some(path) = derived::value_on_path(view, &path)? {
            return Ok(Some(describe_value(&path)));
        }
        // A move can replace a posting in the difference, and a sweep
        // can add a missing membership even to a key on both sides.
        let postings = entries_at(view, &path, before.union(after).cloned())?;
        for (key, posting) in postings {
            let Some(posting) = posting else {
                continue;
            };
            let entry: [&[u8]; 5] = [path[0], path[1], path[2], path[3], &key];
            if holds_value(&posting) {
                return Ok(Some(describe_value(&entry.map(<[u8]>::to_vec))));
            }
            if plain_entry(&posting).is_none() {
                return Ok(Some(format!(
                    "index posting {entry:02x?} has a RID encoding this server cannot edit losslessly"
                )));
            }
        }
    }
    Ok(None)
}

/// Whether index `kind` of `field` holds the keys the current rules give
/// every stored record of `table` (#448): the version's verified-index
/// mark, or, without one, the index checked against one built from the
/// records ([`check_index`]) and the answer kept as its mark. An index
/// another rule wrote (an earlier OpenMaker build's, or FileMaker's where
/// OpenMaker's rules differ or do not key a value) disagrees; so does one
/// with an entry that is not a plain record list ([`plain_entry`]). A
/// disagreeing index is never rebuilt, so the memberships of records no
/// write touches stay as FileMaker wrote them; instead a record changed in
/// it leaves its other entries ([`sweep_index`]).
fn index_agrees(tx: &mut Transaction<'_>, table: &[u8], field: &[u8], kind: u8) -> Read<bool> {
    let id: IndexId = (table.to_vec(), field.to_vec(), kind);
    let derived = tx.derived();
    if let Some(agrees) = derived.marks().get(&id) {
        return Ok(*agrees);
    }
    let started = Instant::now();
    let agrees = check_index(tx, &derived, table, field, kind)?;
    debug!(
        "{}: index {kind} of table {table:02x?} field {field:02x?} checked against its \
         records in {:?}: {}",
        derived.name(),
        started.elapsed(),
        if agrees { "agrees" } else { "disagrees" }
    );
    tx.mark_index(id, agrees);
    Ok(agrees)
}

/// Whether index `kind` of `field` of `table` holds exactly the keys the
/// current rules give every stored record of the table, read through
/// `view`: an index built from the records (`derived::index_entries`),
/// compared with the stored one in one walk that stops at the first
/// difference, the index node holding no value of its own. A text field in
/// a language whose keys this server does not build counts as agreeing:
/// no write changes its text ([`reindex_plan`] refuses that). What a
/// verified-index mark that an index agrees must say
/// (`engine::checking`).
pub(crate) fn check_index(
    view: &dyn View,
    derived: &Derived,
    table: &[u8],
    field: &[u8],
    kind: u8,
) -> Read<bool> {
    let Some(data_type) = be_uint(table)
        .and_then(|t| derived.catalog().table(t))
        .and_then(|t| be_uint(field).and_then(|f| t.field(f)))
        .map(|f| f.data_type)
    else {
        return Ok(true);
    };
    let form = match derived.text_keys(table, field) {
        Some(form) => form,
        None if data_type != DataType::Text => ENGLISH,
        None => return Ok(true),
    };
    let Some(built) =
        derived::index_entries(view, derived, table, field, data_type, kind, form, true)?
    else {
        return Ok(false);
    };
    let path: [&[u8]; 4] = [table, &[keys::INDEXES], field, &[kind]];
    let Some(head) = view.node(&path)? else {
        return Ok(built.is_empty());
    };
    if head.value.is_some() {
        return Ok(false);
    }
    let mut wanted = built.iter();
    for entry in walked_entries(view, &path) {
        let entry = entry?;
        let Some((key, ids)) = wanted.next() else {
            return Ok(false);
        };
        if entry.segment != *key || plain_entry(&entry).as_ref() != Some(ids) {
            return Ok(false);
        }
    }
    Ok(wanted.next().is_none())
}

/// Remove `id` from the index keys only in `before` and add it to those
/// only in `after`, each entry read and written by its key; an index left
/// without entries goes, whatever it was. Returns whether the index changed
/// (its counts are then due, [`recount_index`]).
fn move_record(
    tx: &mut Transaction<'_>,
    table: &[u8],
    field: &[u8],
    index: u8,
    id: u64,
    before: &BTreeSet<Vec<u8>>,
    after: &BTreeSet<Vec<u8>>,
) -> Read<bool> {
    if before == after {
        return Ok(false);
    }
    let path: [&[u8]; 4] = [table, &[keys::INDEXES], field, &[index]];
    let leaving: Vec<Vec<u8>> = before.difference(after).cloned().collect();
    let joining: Vec<Vec<u8>> = after.difference(before).cloned().collect();
    let entries = entries_at(tx, &path, leaving.iter().chain(&joining).cloned())?;
    let at = |key: &[u8]| -> Vec<Vec<u8>> {
        let mut at: Vec<Vec<u8>> = path.iter().map(|s| s.to_vec()).collect();
        at.push(key.to_vec());
        at
    };
    let mut writes = Vec::new();
    for key in &leaving {
        let Some(Some(entry)) = entries.get(key) else {
            continue;
        };
        let records = RidList::from_owned(entry)
            .unwrap_or_default()
            .and_not(&[id].into_iter().collect());
        writes.push((
            at(key),
            (!records.is_empty()).then(|| OwnedNode {
                children: records.entries(),
                ..entry.clone()
            }),
        ));
    }
    for key in &joining {
        // As `OwnedNode::ensure` makes the entry: a new one a list, one
        // there a list from now on, an empty value of its own dropped.
        let mut entry = match entries.get(key) {
            Some(Some(entry)) => entry.clone(),
            _ => OwnedNode::list(key.clone(), Vec::new()),
        };
        if !entry.push && entry.value.as_deref().is_some_and(<[u8]>::is_empty) {
            entry.value = None;
        }
        entry.push = true;
        let mut records = RidList::from_owned(&entry).unwrap_or_default();
        records.insert(id);
        entry.children = records.entries();
        writes.push((at(key), Some(entry)));
    }
    for (at, entry) in writes {
        let written = match entry {
            Some(entry) => tx.replace(at, entry),
            None => tx.remove(at),
        };
        // Not reached: `record_refusal` checked every entry written.
        if let Err(reason) = written {
            tx.refuse(reason);
        }
    }
    if !has_children(tx, &path)? {
        let _ = tx.remove(path.iter().map(|s| s.to_vec()).collect());
    }
    Ok(true)
}

/// Write `table`'s record list `[T, 0d]` with the ids the commit `added`
/// and `removed`, its entries read as a listing of their heads. A list
/// that does not decode is replaced by one of the ids added, as before
/// ([#1240](https://github.com/OpenMaker-Dev/openmaker/issues/1240)).
fn update_record_ids(
    tx: &mut Transaction<'_>,
    table: &[u8],
    added: Vec<u64>,
    removed: Vec<u64>,
) -> Read<()> {
    let path: [&[u8]; 2] = [table, &[keys::RECORD_IDS]];
    let mut ids = RidList::new();
    let view: &dyn View = tx;
    for entry in view.children(&path, Bound::Unbounded, Direction::Forward) {
        let entry = entry?;
        let value = entry.head.value.as_deref().unwrap_or_default();
        if ids.add_entry(&entry.segment, value).is_err() {
            ids = RidList::new();
            break;
        }
    }
    for id in added {
        ids.insert(id);
    }
    if !removed.is_empty() {
        ids = ids.and_not(&removed.into_iter().collect());
    }
    if let Err(reason) = tx.replace(path.map(<[u8]>::to_vec).to_vec(), ids.to_node(Vec::new())) {
        tx.refuse(reason);
    }
    Ok(())
}

/// Make `records` (each with the keys its value gives) hold exactly those
/// keys in `index` (table, field, kind), one that disagrees with the
/// current rules: each leaves every other entry, as an entry another
/// rule wrote for its old value (`1.5` read by an earlier build, a
/// FileMaker word break, a number among letters) is not among the keys
/// its move took it from; and each is put under every key of its value
/// it is missing from, as its move added none when the computed keys
/// did not change (`a_b` to `a b` in Unicode raw). Other records'
/// memberships are not touched. The entries are read in one walk of the
/// index, and each changed one written by its key. The index's counts go
/// into `recount`. Entries outside the computed keys that are not plain
/// ([`plain_entry`]) stay as stored. [`record_refusal`] checked every
/// computed key before any move.
fn sweep_index(
    tx: &mut Transaction<'_>,
    recount: &mut BTreeSet<Recount>,
    (table, field, kind): (&[u8], &[u8], u8),
    records: &BTreeMap<u64, BTreeSet<Vec<u8>>>,
) -> Read<()> {
    let path: [&[u8]; 4] = [table, &[keys::INDEXES], field, &[kind]];
    let swept: RidList = records.keys().copied().collect();
    // Per key, the records its entry must hold.
    let mut wanted: BTreeMap<&[u8], RidList> = BTreeMap::new();
    for (id, keys) in records {
        for key in keys {
            wanted.entry(key).or_default().insert(*id);
        }
    }
    // The entries to write (`None`: removed), by key.
    let mut changed: BTreeMap<Vec<u8>, Option<OwnedNode>> = BTreeMap::new();
    for entry in walked_entries(tx, &path) {
        let entry = entry?;
        let want = wanted.remove(entry.segment.as_slice());
        let Some(list) = plain_entry(&entry) else {
            continue;
        };
        let leaving = list
            .and(&swept)
            .and_not(want.as_ref().unwrap_or(&RidList::new()));
        let joining = want.map_or_else(RidList::new, |w| w.and_not(&list));
        if leaving.is_empty() && joining.is_empty() {
            continue;
        }
        let kept = list.and_not(&leaving).or(&joining);
        let replacement = (!kept.is_empty()).then(|| kept.to_node(entry.segment.clone()));
        changed.insert(entry.segment, replacement);
    }
    // Only missing keys remain in `wanted`.
    for (key, ids) in wanted {
        changed.insert(key.to_vec(), Some(ids.to_node(key.to_vec())));
    }
    if changed.is_empty() {
        return Ok(());
    }
    let index: Vec<Vec<u8>> = path.iter().map(|s| s.to_vec()).collect();
    if tx.node(&path)?.is_some_and(|head| head.value.is_some()) {
        // A list holding an empty value of its own (#754): the sweep writes
        // the index as a list without one, `[kind]` holding its entries,
        // so it is written whole.
        let old = tx.subtree(&path, NO_LIMIT)?.map(Cow::into_owned);
        let mut entries = Vec::new();
        let mut changes = changed.into_iter().peekable();
        for entry in old.map(|node| node.children).unwrap_or_default() {
            while let Some((_, replacement)) = changes.next_if(|(key, _)| *key < entry.segment) {
                entries.extend(replacement);
            }
            match changes.next_if(|(key, _)| *key == entry.segment) {
                Some((_, replacement)) => entries.extend(replacement),
                None => entries.push(entry),
            }
        }
        entries.extend(changes.filter_map(|(_, replacement)| replacement));
        let written = match entries.is_empty() {
            true => tx.remove(index),
            false => tx.replace(index, OwnedNode::list(vec![kind], entries)),
        };
        if let Err(reason) = written {
            tx.refuse(reason);
        }
    } else {
        for (key, replacement) in changed {
            let mut at = index.clone();
            at.push(key);
            let written = match replacement {
                Some(entry) => tx.replace(at, entry),
                None => tx.remove(at),
            };
            if let Err(reason) = written {
                tx.refuse(reason);
            }
        }
        if !has_children(tx, &path)? {
            let _ = tx.remove(index);
        }
    }
    recount.insert((table.to_vec(), field.to_vec(), kind, counts_key(kind)));
    Ok(())
}

/// Count an index's entries and distinct keys into its counts leaf
/// (write-path.md 5.5; FileMaker Server's own counts drift, so these
/// are recomputed, once per commit), the index read in one walk. A
/// counts node of another shape than the 16-byte leaf this writes is
/// FileMaker's or unknown: it is left as it is, not replaced.
fn recount_index(
    tx: &mut Transaction<'_>,
    table: &[u8],
    field: &[u8],
    index: u8,
    counts: u8,
) -> Read<()> {
    let counts_path: [&[u8]; 4] = [table, &[keys::INDEXES], field, &[counts]];
    if let Some(head) = tx.node(&counts_path)? {
        let unknown = head.value.as_ref().is_none_or(|v| v.len() != 16)
            || (head.list && has_children(tx, &counts_path)?);
        if unknown {
            warn!(
                "{}: the counts of index {index} of field {field:02x?} in table {table:02x?} \
                 have an unknown shape and are left as they are",
                tx.derived().name()
            );
            return Ok(());
        }
    }
    let (entries, distinct) = walked_counts(tx, &[table, &[keys::INDEXES], field, &[index]])?;
    let mut value = (entries as u64).to_be_bytes().to_vec();
    value.extend((distinct as u64).to_be_bytes());
    let path = counts_path.map(<[u8]>::to_vec).to_vec();
    if let Err(reason) = tx.put(path, OwnedNode::leaf(Vec::new(), value)) {
        tx.refuse(reason);
    }
    Ok(())
}

/// The records the entries of the index at `path` hold, each entry's as
/// `RidList::from_owned` decodes it (0 for one that does not decode), and
/// the number of entries, read in one walk of the index.
fn walked_counts(view: &dyn View, path: &[&[u8]]) -> Read<(usize, usize)> {
    let (mut entries, mut distinct) = (0usize, 0usize);
    let mut current: Option<Option<RidList>> = None;
    for step in view.walk(path) {
        let step = step?;
        match step.depth {
            1 => {
                if let Some(Some(list)) = current.take() {
                    entries += list.len();
                }
                distinct += 1;
                current = Some(Some(RidList::new()));
            }
            2 => {
                if let Some(slot) = current.as_mut() {
                    if let Some(list) = slot {
                        let value = step.head.value.as_deref().unwrap_or_default();
                        if list.add_entry(&step.segment, value).is_err() {
                            *slot = None;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(Some(list)) = current {
        entries += list.len();
    }
    Ok((entries, distinct))
}

/// Within a commit, adjust the counts of the members of `table`'s library
/// by `deltas` (a member at 0 deleted), through the library's rules
/// (`library::adjust_changes`); an adjustment they refuse refuses the
/// commit, and a member the library does not hold is passed over.
fn adjust_container_counts(
    tx: &mut Transaction<'_>,
    table: &[u8],
    deltas: BTreeMap<Vec<u8>, i32>,
) -> Read<()> {
    let path: [&[u8]; 2] = [table, &[LIBRARY]];
    for (member, delta) in deltas.into_iter().filter(|(_, d)| *d != 0) {
        let decided = {
            let view: &dyn View = tx;
            match library::refusal(view, &path, None, Some((&member, delta)))? {
                Some(reason) => Err(reason),
                None => Ok(library::adjust_changes(
                    &library::At { view, path: &path },
                    &member,
                    delta,
                )?),
            }
        };
        match decided {
            Ok(Some((_, changes))) => crate::containers::write(tx, &path, changes),
            Ok(None) => {}
            Err(reason) => tx.refuse(reason),
        }
    }
    Ok(())
}

/// How many times each library member is named by a container value of
/// `table`'s records and global values (its cells a container field's,
/// `Derived::container_cell`), read through `view`.
fn naming_cells(view: &dyn View, derived: &Derived, table: &[u8]) -> Read<BTreeMap<Vec<u8>, i64>> {
    let mut naming = BTreeMap::new();
    let mut count = |cell: &OwnedNode| {
        if derived.container_cell(table, &cell.segment) {
            if let Some(member) = member_key(cell) {
                *naming.entry(member).or_default() += 1;
            }
        }
    };
    let globals: [&[u8]; 2] = [table, &[keys::GLOBALS]];
    if let Some(values) = view.subtree(&globals, NO_LIMIT)? {
        values.children.iter().for_each(&mut count);
    }
    let records: [&[u8]; 2] = [table, &[keys::RECORDS]];
    for record in view.subtrees(&records, Bound::Unbounded, Direction::Forward, NO_LIMIT) {
        record?.children.iter().for_each(&mut count);
    }
    Ok(naming)
}

/// How many of `removed` references to `member` a release may spend: only
/// those the member holds beyond the ones names still in the table need
/// (`surviving`), and beyond those this change itself counted (`counted`).
fn guarded_container_release(
    view: &dyn View,
    derived: &Derived,
    table: &[u8],
    member: &[u8],
    counted: i32,
    surviving: i64,
    removed: i32,
) -> Read<i32> {
    let path: [&[u8]; 2] = [table, &[LIBRARY]];
    let stored = library::reference_count_at(&library::At { view, path: &path }, member)?;
    let available = i64::from(stored) - i64::from(counted) - surviving.max(0);
    let release = available.clamp(0, i64::from(removed)) as i32;
    if release < removed {
        warn!(
            "{}: table {table:02x?} member {member:02x?}: held {} container release(s)",
            derived.name(),
            removed - release
        );
    }
    Ok(release)
}
