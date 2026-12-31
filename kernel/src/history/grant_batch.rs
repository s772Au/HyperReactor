//! A read set for one Host ledger reconciliation. No cross-pass cache.
use super::{Archive, Error, Grant, HashMap, Result, decode_grant, grant_row_from};

const HOLDERS_PER_QUERY: usize = 128;

impl Archive {
    /// Preserve the single-holder decoder, revocation rules and id order.
    /// If another connection commits across this pass, discard the whole
    /// snapshot. The caller retries using its ordinary per-holder reads.
    pub(crate) fn reconciliation_rows(
        &self,
        mut holders: Vec<&str>,
    ) -> Result<HashMap<String, Vec<Grant>>> {
        holders.sort_unstable();
        holders.dedup();
        let mut rows = HashMap::<String, Vec<Grant>>::with_capacity(holders.len());
        let version = || {
            self.db
                .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
        };
        let before = version()?;
        let tx = self.db.unchecked_transaction()?;
        let mut denied = self.revoked_grant_ids()?;
        for group in holders.chunks(HOLDERS_PER_QUERY) {
            // Only placeholders are interpolated. The holder index bounds
            // work to the current ledger even for a long-running archive.
            let params = vec!["?"; group.len()].join(",");
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT id,holder,verb,scope,node,fields,issuer,derived_from,at \
                 FROM grants WHERE holder IN ({params}) ORDER BY id"
            ))?;
            let grants = stmt.query_map(rusqlite::params_from_iter(group), grant_row_from)?;
            for row in grants {
                let grant = decode_grant(row?)?;
                rows.entry(grant.holder.clone()).or_default().push(grant);
            }
        }
        // SQLite pins the grant and intent tables. The pending-read set
        // and durable journal are external to that transaction.
        denied.extend(self.revoked_grant_ids()?);
        tx.commit()?;
        if version()? != before {
            return Err(Error::Unavailable);
        }
        if !denied.is_empty() {
            for grants in rows.values_mut() {
                grants.retain(|grant| !denied.contains(&grant.id));
            }
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        history::{Principal, Scope, Verb},
        inference::Protocol,
        prompt::CachePoint,
    };
    use serde_json::json;
    use std::{
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    struct File(PathBuf);
    impl Drop for File {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm", ".revocations"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    fn archive(label: &str) -> (File, Archive, i64) {
        let file = File(std::env::temp_dir().join(format!(
            "hrt-grant-batch-{}-{label}-{}.sqlite",
            std::process::id(),
            super::super::wall_clock()
        )));
        let mut archive = Archive::open_temporary(&file.0).unwrap();
        let root = CachePoint::committed(
            vec![json!({"role":"user","content":"sample"})],
            vec![],
            Protocol::Functions,
        )
        .unwrap();
        let id = archive.save(&root).unwrap();
        (file, archive, id)
    }

    fn compare(archive: &Archive, holders: &[&str]) {
        let mut rows = archive.reconciliation_rows(holders.to_vec()).unwrap();
        for holder in holders {
            assert_eq!(
                rows.get(*holder).map_or(&[][..], Vec::as_slice),
                archive.live_grants_of(holder).unwrap()
            );
        }
        for holder in holders {
            rows.remove(*holder);
        }
        assert!(rows.is_empty());
    }

    #[test]
    fn holder_batches_match_individual_reads_across_boundaries_and_reopen() {
        let (file, mut db, root) = archive("holders");
        let principal = Principal::host();
        let names: Vec<_> = (0..2 * HOLDERS_PER_QUERY + 1)
            .map(|i| format!("holder {i}"))
            .collect();
        let mut holders: Vec<_> = names.iter().map(String::as_str).collect();
        holders.extend(["missing", "a?,'", "holder 0"]);
        for name in &names {
            db.grant(&principal, name, Verb::Read, Scope::Branch, root, None)
                .unwrap();
        }
        let id = db
            .grant(
                &principal,
                "a?,'",
                Verb::Read,
                Scope::Node,
                root,
                Some(&["a", "b"]),
            )
            .unwrap();
        db.grant_paths(
            &principal,
            "a?,'",
            Verb::Read,
            Scope::Node,
            root,
            &["data.key"],
        )
        .unwrap();
        db.grant(&principal, "other", Verb::Read, Scope::Branch, root, None)
            .unwrap();
        compare(&db, &holders);
        db.mark_failed_read_revoke(id, Some("a?,'"));
        compare(&db, &holders);
        db.mark_failed_read_revoke(id, None);
        let mut writer = Archive::open_temporary(&file.0).unwrap();
        writer.revoke_grant(&principal, id).unwrap();
        writer
            .grant(
                &principal,
                "a?,'",
                Verb::Read,
                Scope::Node,
                root,
                Some(&["b"]),
            )
            .unwrap();
        compare(&db, &holders);
        drop(writer);
        drop(db);
        compare(&Archive::open(&file.0).unwrap(), &holders);
    }

    #[test]
    fn racing_commit_discards_stale_results_before_holder_retry() {
        let (file, mut db, root) = archive("concurrent");
        let principal = Principal::host();
        let mut victim = 0;
        let names: Vec<_> = (0..HOLDERS_PER_QUERY + 1)
            .map(|i| format!("T{i}"))
            .collect();
        for name in &names {
            victim = db
                .grant(&principal, name, Verb::Read, Scope::Branch, root, None)
                .unwrap();
        }
        let mut writer = Archive::open_temporary(&file.0).unwrap();
        let changed = Arc::new(AtomicBool::new(false));
        let flag = changed.clone();
        // The WAL writer can commit while the reader is scanning. Synchronise
        // on SQLite progress, independent of OS thread scheduling.
        db.db
            .progress_handler(
                250,
                Some(move || {
                    if !flag.swap(true, Ordering::SeqCst) {
                        writer.revoke_grant(&principal, victim).unwrap();
                    }
                    false
                }),
            )
            .unwrap();
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        let snapshot = db.reconciliation_rows(names.clone());
        db.db.progress_handler(0, None::<fn() -> bool>).unwrap();
        assert!(changed.load(Ordering::SeqCst));
        assert!(matches!(snapshot, Err(Error::Unavailable)));
        assert!(db.live_grants_of(names.last().unwrap()).unwrap().is_empty());
        compare(&db, &names);
    }

    #[test]
    fn failed_delete_corrupt_journal_and_reused_id_keep_their_original_meaning() {
        let (file, mut db, root) = archive("intent");
        let principal = Principal::host();
        let id = db
            .grant(&principal, "victim", Verb::Read, Scope::Branch, root, None)
            .unwrap();
        db.db.execute_batch("CREATE TRIGGER block_delete BEFORE DELETE ON grants BEGIN SELECT RAISE(ABORT,'busy'); END;").unwrap();
        assert!(db.revoke_grant(&principal, id).is_err());
        let holders = ["victim", "new", "missing"];
        compare(&db, &holders);
        assert!(db.live_grants_of("victim").unwrap().is_empty());
        db.db.execute_batch("DROP TRIGGER block_delete").unwrap();
        // Reopen another connection to check persisted fingerprints without
        // the first connection's in-memory revocation marker.
        let other = Archive::open_temporary(&file.0).unwrap();
        other
            .db
            .execute("UPDATE grants SET holder='new',at=at+1 WHERE id=?1", [id])
            .unwrap();
        compare(&other, &holders);
        assert_eq!(other.live_grants_of("new").unwrap().len(), 1);
        std::fs::write(other.journal.as_ref().unwrap(), b"{broken").unwrap();
        assert!(other.reconciliation_rows(holders.to_vec()).is_err());
        assert!(other.live_grants_of("new").is_err());
    }
}
