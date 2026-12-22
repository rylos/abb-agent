//! Which btrfs checksums the NAS reads. After each upload the NAS mounts the volumes of the
//! version's mount map to check it, and fails the version when it cannot mount one (its log then
//! says the version is damaged by insufficient system resources, so the mount test failed). Its
//! kernel decides: DSM on Linux 4.4 or 3.10, most models, reads btrfs only with crc32c checksums;
//! DSM on 5.10, a few recent models, reads every type. Nothing the agent can ask tells the
//! kernel, so it finds out from the NAS's verdict on a version that gives it a mounted btrfs
//! volume with another checksum (a test), and keeps the answer for the NAS it learned it on.
//!
//! Only versions whose upload the agent finished (`check_complete` accepted) count: a network
//! drop or a crash during the test proves nothing. Their verdict is read by the next backup that
//! sends such volumes, whether or not the service runs; a pass only an hour after the test, so
//! that it is the NAS's and not the status the agent itself reported. Only the backup, which holds
//! the backup lock, writes the file.

use crate::config::NasChecksums;
use crate::session::Session;
use crate::state::{STATE_DIR, write_atomic};
use abb_proto::transport::Error;
use abb_proto::{Connection, Value};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A version whose status is still not final after this long proves nothing.
const PENDING_SECS: u64 = 7 * 86400;
/// A pass read sooner than this after the version may be the status the agent reported, before
/// the NAS's check ended.
const SETTLE_SECS: u64 = 3600;

/// What the agent knows about the NAS's btrfs checksums (`nas-checksums.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Known {
    /// The NAS, "<ds_id> <model>": another one, or this one moved to other hardware, is
    /// tested again.
    pub nas: String,
    /// "" not known, "all" every checksum, "crc32c" only crc32c.
    pub reads: String,
    /// Result on the server, version and time of the last version that gave the NAS such
    /// volumes and whose upload the agent finished, until its verdict is read (0: none), and
    /// whether the agent reported it partial itself.
    pub pending_result: u64,
    pub pending_version: u64,
    pub pending_since: u64,
    pub pending_partial: bool,
    /// The version whose verdict taught `reads`, and when.
    pub learned_version: u64,
    pub learned: u64,
}

impl Known {
    fn path() -> PathBuf {
        Path::new(STATE_DIR).join("nas-checksums.json")
    }

    pub fn load() -> Known {
        std::fs::read_to_string(Self::path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    fn save(&self) -> std::io::Result<()> {
        write_atomic(&Self::path(), serde_json::to_string_pretty(self).map_err(std::io::Error::other)?.as_bytes(), 0o644)
    }
}

/// The server's final status of a version, as far as the NAS's check goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The NAS read every volume it was given.
    Passed,
    /// The NAS failed it after the upload: it could not mount a volume.
    Failed,
    /// Final, but it says nothing about the check (partial, cancelled, still not final after
    /// days).
    Inconclusive,
    /// Not final yet, or not known.
    NotFinal,
}

pub fn verdict(status: &str) -> Verdict {
    match status {
        "success" | "complete" => Verdict::Passed,
        s if s.starts_with("fail") || s.starts_with("error") => Verdict::Failed,
        s if s == "partial" || s.starts_with("cancel") => Verdict::Inconclusive,
        _ => Verdict::NotFinal,
    }
}

/// The server's answer about the pending version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    /// Its status.
    Status(String),
    /// An error for that result (e.g. no longer known).
    ServerError(String),
    /// No answer.
    Unreachable,
}

/// What the answer about the pending version means, and how to name it for the journal.
fn judge(k: &Known, reply: &Reply, now: u64) -> (Verdict, String) {
    let (v, said) = match reply {
        Reply::Unreachable => return (Verdict::NotFinal, String::new()),
        Reply::ServerError(e) => (Verdict::NotFinal, e.clone()),
        Reply::Status(s) => {
            let mut v = verdict(s);
            // The partial status the agent reported itself: the NAS did not fail the version.
            if v == Verdict::Inconclusive && s == "partial" && k.pending_partial {
                v = Verdict::Passed;
            }
            if v == Verdict::Passed && now < k.pending_since + SETTLE_SECS {
                v = Verdict::NotFinal;
            }
            (v, s.clone())
        }
    };
    if v == Verdict::NotFinal && now > k.pending_since + PENDING_SECS {
        let said = if said.is_empty() { "not final".into() } else { said };
        return (Verdict::Inconclusive, format!("{said}, still after {} days", PENDING_SECS / 86400));
    }
    (v, said)
}

/// What the verdict on the pending version teaches. A failure of a version given while the NAS
/// was known to read every checksum makes it unknown again (an incremental backup tests again),
/// not "crc32c": that failure may have had another cause.
pub fn learn(k: &Known, v: Verdict, now: u64) -> Known {
    if v == Verdict::NotFinal {
        return k.clone();
    }
    let mut n = Known { pending_result: 0, pending_version: 0, pending_since: 0, pending_partial: false, ..k.clone() };
    let taught = match (k.reads.as_str(), v) {
        ("all", Verdict::Failed) => Some(""),
        ("all", _) => None,
        (_, Verdict::Passed) => Some("all"),
        (_, Verdict::Failed) => Some("crc32c"),
        _ => Some(""),
    };
    if let Some(r) = taught {
        n.reads = r.into();
        (n.learned_version, n.learned) = if r.is_empty() { (0, 0) } else { (k.pending_version, now) };
    }
    n
}

/// What a version does with its mounted btrfs volumes whose checksum is not crc32c.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Given to the NAS to mount: it reads them.
    Give,
    /// Given to the NAS to find out whether it reads them.
    Test,
    /// Left out of the mount map: stored in the image, not checked by the NAS, not browsable.
    Keep(Why),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// `nas_checksums = "crc32c"`.
    Setting,
    /// A test showed that the NAS reads only crc32c.
    Crc32c,
    /// The verdict on the last test is not known yet.
    Pending,
    /// A full backup, or one of these volumes has no base: on most NASes the test would fail a
    /// whole upload.
    NoBase,
    /// The agent could not ask the NAS who it is, or record what it learns.
    Unsure,
}

/// `based`: an incremental backup in which each of these volumes has its own base.
pub fn plan(setting: NasChecksums, k: &Known, based: bool) -> Plan {
    match setting {
        NasChecksums::Crc32c => Plan::Keep(Why::Setting),
        NasChecksums::All => Plan::Give,
        NasChecksums::Auto => match k.reads.as_str() {
            "all" => Plan::Give,
            "crc32c" => Plan::Keep(Why::Crc32c),
            _ if k.pending_result != 0 => Plan::Keep(Why::Pending),
            _ if based => Plan::Test,
            _ => Plan::Keep(Why::NoBase),
        },
    }
}

/// The knowledge for this NAS: kept if it was learned on it, otherwise started over.
fn for_nas(k: Known, nas: String) -> Known {
    if k.nas == nas {
        return k;
    }
    if !k.nas.is_empty() {
        eprintln!("another NAS ({nas}, before: {}): which btrfs checksums it reads is found out again", k.nas);
    }
    Known { nas, ..Known::default() }
}

/// The model in a `query_server_info` reply ("" from an Active Backup that does not say).
fn model(r: &Value) -> &str {
    let dsm = r.get("dsm").or_else(|| r.get("server").and_then(|s| s.get("dsm")));
    dsm.and_then(|d| d.get("unique")).and_then(Value::as_str).unwrap_or("")
}

/// The status in a `get_running_task_result` reply.
fn status(r: &Value) -> &str {
    r.get("running_task_result").and_then(|t| t.get("status")).and_then(Value::as_str).unwrap_or("")
}

/// Before a version that sends such volumes: reads the NAS's verdict on the pending version, then
/// decides what this one does with them.
pub fn decide(sess: &Session, c: &mut Connection, based: bool, now: u64) -> Plan {
    let setting = crate::config::get().btrfs.nas_checksums;
    if setting != NasChecksums::Auto {
        return plan(setting, &Known::default(), based);
    }
    // `query_server_info` needs no login.
    let nas = match sess.call(c, "query_server_info", vec![]) {
        Ok(r) => format!("{} {}", sess.state.ds_id, model(&r)),
        Err(e) => {
            eprintln!("query_server_info: {e}");
            return Plan::Keep(Why::Unsure);
        }
    };
    let mut k = for_nas(Known::load(), nas);
    let mut lesson_of = None;
    if k.pending_result != 0 {
        let reply = match sess.call(c, "get_running_task_result", vec![("result_id", Value::Int(k.pending_result))]) {
            Ok(r) => Reply::Status(status(&r).to_string()),
            Err(Error::Server { code, reason }) => Reply::ServerError(format!("server error 0x{code:x}: {reason}")),
            Err(e) => {
                eprintln!("get_running_task_result {}: {e}", k.pending_result);
                Reply::Unreachable
            }
        };
        let (v, said) = judge(&k, &reply, now);
        let before = k.clone();
        k = learn(&before, v, now);
        lesson_of = Some((before, v, said));
    }
    if let Err(e) = k.save() {
        // Without the record a failed test would be repeated at every incremental backup.
        eprintln!("saving {}: {e}", Known::path().display());
        return Plan::Keep(Why::Unsure);
    }
    let p = plan(setting, &k, based);
    if let Some((before, v, said)) = lesson_of
        && let Some(line) = lesson(&before, &k, v, &said, p == Plan::Test)
    {
        eprintln!("{line}");
    }
    p
}

/// The NAS was given such volumes in a version whose upload the agent finished, reported partial
/// or not: its verdict is read by the next backup that sends them.
pub fn given(result_id: u64, version_id: u64, partial: bool, now: u64) {
    if crate::config::get().btrfs.nas_checksums != NasChecksums::Auto {
        return;
    }
    let k = Known { pending_result: result_id, pending_version: version_id, pending_since: now, pending_partial: partial, ..Known::load() };
    if let Err(e) = k.save() {
        eprintln!("saving {}: {e}", Known::path().display());
    }
}

/// The journal line for what a verdict taught, if anything. `testing`: the backup that read it
/// is itself a new test.
fn lesson(before: &Known, after: &Known, v: Verdict, said: &str, testing: bool) -> Option<String> {
    let version = before.pending_version;
    let again = if testing { "this backup tests again" } else { "an incremental backup with a base for them tests again" };
    Some(match (before.reads.as_str(), after.reads.as_str()) {
        (_, "all") if before.reads != "all" => format!(
            "the NAS read the btrfs volumes with checksums other than crc32c in version {version}: from now on it gets them to mount and checks them, and its portal should let their files be browsed"
        ),
        (_, "crc32c") => format!(
            "the NAS failed version {version}, which gave it btrfs volumes with checksums other than crc32c: it reads btrfs only with crc32c (a kernel older than 5.5; its log blames insufficient system resources and the mount test). From now on such volumes are stored in the image without its check, and their files cannot be browsed or restored from the portal. If `uname -r` on the NAS shows 5.5 or later, the failure had another cause: set nas_checksums = \"all\" in [btrfs], restart the service, and report it"
        ),
        ("all", "") => format!("the NAS failed version {version}, which gave it btrfs volumes with checksums other than crc32c as before: {again}"),
        (_, "") if v == Verdict::Inconclusive => {
            format!("version {version} ({said}) does not tell whether the NAS reads btrfs checksums other than crc32c: {again}")
        }
        _ => return None,
    })
}

/// What a plan means, for the journal and the terminal: (long, short).
pub fn describe(plan: Plan, k: &Known) -> (String, &'static str) {
    match plan {
        Plan::Give => ("given to the NAS to mount: it reads them".into(), "checked by the NAS"),
        Plan::Test => (
            "given to the NAS as a test of whether it reads them: a NAS on Linux older than 5.5 (most DSM models) fails this version after the upload, and later versions then leave such volumes out of its check".into(),
            "given to the NAS as a test: a NAS that reads only crc32c fails this version",
        ),
        Plan::Keep(why) => {
            let because = match why {
                Why::Setting => "nas_checksums = \"crc32c\" in [btrfs]".to_string(),
                Why::Crc32c => format!("the NAS reads btrfs only with crc32c: it failed version {}", k.learned_version),
                Why::Pending => format!("its verdict on version {} is not known yet", k.pending_version),
                Why::NoBase => "a test waits for an incremental backup that has a base for them".into(),
                Why::Unsure => "the agent could not ask the NAS, or record its answer".into(),
            };
            (
                format!("not given to the NAS to mount ({because}): stored in the image without its check, and their files cannot be browsed or restored from the portal"),
                "not checked by the NAS, not browsable in the portal",
            )
        }
    }
}

/// For `fetch_result`: what a failure of the pending version means.
pub fn failure_note(result_id: u64) -> Option<String> {
    let k = Known::load();
    if k.pending_result != result_id || result_id == 0 || crate::config::get().btrfs.nas_checksums == NasChecksums::All {
        return None;
    }
    Some(if k.reads == "all" {
        "this version gave the NAS btrfs volumes with checksums other than crc32c, which it read before: an incremental backup tests again whether it reads them".into()
    } else {
        "this version gave the NAS btrfs volumes with checksums other than crc32c, to find out whether it reads them: a NAS on Linux older than 5.5 fails such a version (its log: insufficient system resources, mount test). The next backup leaves them out of its check".into()
    })
}

/// For `status`: what the agent knows about the NAS it is paired with (`ds_id`), if anything
/// worth showing.
pub fn status_line(ds_id: &str) -> Option<String> {
    match crate::config::get().btrfs.nas_checksums {
        NasChecksums::Crc32c => return Some("nas_checksums = \"crc32c\": volumes with others are not checked by the NAS nor browsable".into()),
        NasChecksums::All => return Some("nas_checksums = \"all\": the NAS checks volumes with any checksum".into()),
        NasChecksums::Auto => {}
    }
    let k = Known::load();
    if !k.nas.starts_with(&format!("{ds_id} ")) {
        return None;
    }
    match k.reads.as_str() {
        "all" => Some(format!("the NAS reads every checksum (version {})", k.learned_version)),
        "crc32c" => Some(format!("the NAS reads only crc32c (version {} failed): volumes with others are not checked by it nor browsable", k.learned_version)),
        _ if k.pending_result != 0 => Some(format!("test version {}: the NAS's verdict is read by the next backup", k.pending_version)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(reads: &str, pending: u64) -> Known {
        Known { nas: "ds M1".into(), reads: reads.into(), pending_result: pending, pending_version: pending + 1000, pending_since: 5, ..Known::default() }
    }

    #[test]
    fn final_statuses() {
        assert_eq!(verdict("success"), Verdict::Passed);
        assert_eq!(verdict("complete"), Verdict::Passed);
        assert_eq!(verdict("failure"), Verdict::Failed);
        assert_eq!(verdict("error"), Verdict::Failed);
        assert_eq!(verdict("partial"), Verdict::Inconclusive);
        assert_eq!(verdict("canceled"), Verdict::Inconclusive);
        for s in ["", "running", "backing_up"] {
            assert_eq!(verdict(s), Verdict::NotFinal, "{s}");
        }
    }

    #[test]
    fn answers_about_the_pending_version() {
        let k = known("", 7);
        let later = k.pending_since + SETTLE_SECS;
        let status = |s: &str| Reply::Status(s.into());
        assert_eq!(judge(&k, &status("success"), later).0, Verdict::Passed);
        assert_eq!(judge(&k, &status("failure"), k.pending_since).0, Verdict::Failed);
        // A pass right after the version may be the status the agent itself reported.
        assert_eq!(judge(&k, &status("success"), later - 1).0, Verdict::NotFinal);
        // Partial: a pass if the agent reported it so, otherwise the NAS downgraded it.
        assert_eq!(judge(&k, &status("partial"), later).0, Verdict::Inconclusive);
        let p = Known { pending_partial: true, ..k.clone() };
        assert_eq!(judge(&p, &status("partial"), later).0, Verdict::Passed);
        assert_eq!(judge(&p, &status("partial"), later - 1).0, Verdict::NotFinal);
        // An error about that result, or no answer: wait, never test again at once.
        assert_eq!(judge(&k, &Reply::ServerError("gone".into()), later).0, Verdict::NotFinal);
        assert_eq!(judge(&k, &Reply::Unreachable, later).0, Verdict::NotFinal);
        // Only an answer still not final after days ends the wait; no answer does not.
        let days = k.pending_since + PENDING_SECS + 1;
        assert_eq!(judge(&k, &status("running"), days), (Verdict::Inconclusive, "running, still after 7 days".into()));
        assert_eq!(judge(&k, &status(""), days), (Verdict::Inconclusive, "not final, still after 7 days".into()));
        assert_eq!(judge(&k, &Reply::ServerError("gone".into()), days).0, Verdict::Inconclusive);
        assert_eq!(judge(&k, &Reply::Unreachable, days).0, Verdict::NotFinal);
        assert_eq!(judge(&k, &status("running"), days - 1).0, Verdict::NotFinal);
    }

    #[test]
    fn what_a_verdict_teaches() {
        // A test: passed, failed, or nothing learned (tested again).
        let t = Known { pending_partial: true, ..known("", 7) };
        let all = learn(&t, Verdict::Passed, 100);
        assert_eq!((all.reads.as_str(), all.pending_result, all.pending_partial, all.learned_version, all.learned), ("all", 0, false, 1007, 100));
        let crc = learn(&t, Verdict::Failed, 100);
        assert_eq!((crc.reads.as_str(), crc.pending_result, crc.learned_version), ("crc32c", 0, 1007));
        let none = learn(&t, Verdict::Inconclusive, 100);
        assert_eq!((none.reads.as_str(), none.pending_result), ("", 0));
        // Not final: nothing changes, the version stays pending.
        assert_eq!(learn(&t, Verdict::NotFinal, 100), t);
        // Known to read every checksum: a failure makes it unknown again, never crc32c at once.
        let a = Known { learned_version: 3, learned: 9, ..known("all", 8) };
        let again = learn(&a, Verdict::Failed, 100);
        assert_eq!((again.reads.as_str(), again.pending_result, again.learned_version), ("", 0, 0));
        let kept = learn(&a, Verdict::Passed, 100);
        assert_eq!((kept.reads.as_str(), kept.pending_result, kept.learned_version), ("all", 0, 3));
        assert_eq!(learn(&a, Verdict::Inconclusive, 100).reads, "all");
    }

    #[test]
    fn what_a_version_does() {
        let auto = NasChecksums::Auto;
        // Not known: a test only in an incremental backup with a base for every such volume, and
        // never while the last test's verdict is pending.
        assert_eq!(plan(auto, &known("", 0), true), Plan::Test);
        assert_eq!(plan(auto, &known("", 0), false), Plan::Keep(Why::NoBase));
        assert_eq!(plan(auto, &known("", 7), true), Plan::Keep(Why::Pending));
        assert_eq!(plan(auto, &known("all", 7), false), Plan::Give);
        assert_eq!(plan(auto, &known("crc32c", 0), true), Plan::Keep(Why::Crc32c));
        // The setting wins over what was learned.
        assert_eq!(plan(NasChecksums::Crc32c, &known("all", 0), true), Plan::Keep(Why::Setting));
        assert_eq!(plan(NasChecksums::All, &known("crc32c", 0), false), Plan::Give);
    }

    #[test]
    fn what_the_journal_says() {
        let t = known("", 7);
        let said = |after: &str, v, testing| lesson(&t, &Known { reads: after.into(), ..t.clone() }, v, "partial", testing);
        assert!(said("all", Verdict::Passed, false).unwrap().contains("in version 1007"));
        assert!(said("crc32c", Verdict::Failed, false).unwrap().contains("restart the service"));
        assert!(said("", Verdict::Inconclusive, true).unwrap().ends_with("(partial) does not tell whether the NAS reads btrfs checksums other than crc32c: this backup tests again"));
        assert!(said("", Verdict::Inconclusive, false).unwrap().ends_with("an incremental backup with a base for them tests again"));
        assert_eq!(said("", Verdict::NotFinal, false), None);
    }

    #[test]
    fn another_nas_starts_over() {
        let k = known("crc32c", 0);
        assert_eq!(for_nas(k.clone(), "ds M1".into()), k);
        assert_eq!(for_nas(k, "ds2 M2".into()), Known { nas: "ds2 M2".into(), ..Known::default() });
        assert_eq!(for_nas(Known::default(), "ds M1".into()).nas, "ds M1");
    }

    #[test]
    fn replies_of_the_server() {
        // query_server_info has the DSM block twice; older packages may have neither.
        let dsm = Value::map([("unique", Value::str("M1")), ("major", Value::Int(7))]);
        assert_eq!(model(&Value::map([("dsm", dsm.clone())])), "M1");
        assert_eq!(model(&Value::map([("server", Value::map([("dsm", dsm)]))])), "M1");
        assert_eq!(model(&Value::map([("ds_id", Value::str("x"))])), "");
        let r = Value::map([("running_task_result", Value::map([("status", Value::str("failure"))]))]);
        assert_eq!(status(&r), "failure");
        assert_eq!(status(&Value::map([("ds_id", Value::str("x"))])), "");
    }

    #[test]
    fn older_files_load() {
        let k: Known = serde_json::from_str("{}").unwrap();
        assert_eq!(k, Known::default());
        let k: Known = serde_json::from_str(r#"{"nas":"d M","reads":"crc32c","future":1}"#).unwrap();
        assert_eq!(k.reads, "crc32c");
    }
}
