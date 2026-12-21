//! `SYNO.DownloadStation.Task` — listing, pausing and deleting tasks.
//!
//! DSM 7 also ships `SYNO.DownloadStation2.Task` (what the web UI drives), but
//! its `list` method is undocumented, returns numeric statuses and a different
//! `additional` shape. This client uses the documented **v1** API, which is
//! still present and supported on DSM 7 and returns the string statuses and
//! object file lists [`crate::model`] is built around — hence
//! [`DS_TASK_SUPPORTED`] being pinned to `(1, 1)` rather than following the
//! NAS up to whatever it advertises. List, delete, pause and resume all come
//! from the same v1 API, so there is no mixed-API seam.
//!
//! Parameter construction is a pure function ([`build_list_params`],
//! [`build_ds_id_params`]) per the `build_*_params` convention: Download
//! Station encodes list-valued parameters as **comma-separated strings**, while
//! File Station wants JSON arrays, and that difference is worth having in
//! exactly one testable place.
//!
//! ⚠️ **`delete`, `pause` and `resume` report failure per task, not in the
//! envelope.** They answer `{"success": true, "data": [{"id": …, "error": 0}]}`
//! even when a task could not be touched, so [`check_task_results`] is the step
//! that turns a non-zero per-item code into an error. Reading only `success`
//! would report a failed delete as a success — and the delete ordering depends
//! on knowing that a pause actually happened.

use serde::Deserialize;

use crate::api::client::{SynoClient, VersionRange};
use crate::error::{Error, Result};
use crate::model::{Task, TaskFile, TaskList};

/// The `getinfo` payload [`task_files`] reads: ids and file lists only.
///
/// ⚠️ **Not [`TaskList`].** A multi-id `getinfo` on a real DSM 7 NAS reports
/// the *first* task's `status` as a string (`"seeding"`) and **every later
/// one as a number** (`8`). The [`Task`] parser rejects that, so every batch
/// of more than one task failed. Nothing here needs the status, so it is not
/// read. `task_info`, which does need it, only ever asks about one id.
#[derive(Debug, Default, Deserialize)]
struct FilesList {
    #[serde(default)]
    tasks: Vec<FilesTask>,
}

#[derive(Debug, Deserialize)]
struct FilesTask {
    #[serde(default)]
    id: String,
    #[serde(default)]
    additional: FilesAdditional,
}

#[derive(Debug, Default, Deserialize)]
struct FilesAdditional {
    /// Absent for a torrent DSM has unloaded (a `finished` one): an empty list,
    /// the same reading the `Task` parser gives it.
    #[serde(default)]
    file: Vec<TaskFile>,
}

/// The Download Station task API.
pub const DS_TASK_API: &str = "SYNO.DownloadStation.Task";

/// Version range this client implements.
///
/// Pinned to v1 deliberately — see the module docs. Widening this without
/// reworking [`crate::model`] would silently change the status encoding.
pub const DS_TASK_SUPPORTED: VersionRange = (1, 1);

/// The `additional` blocks the poll asks for: `detail` for destination and peer
/// counts, `transfer` for progress and speeds.
///
/// ⚠️ **Not `file`.** It is the one block `delete.rs` needs and nothing on
/// screen does, and it is the expensive one: measured on a real DSM 7 NAS (31
/// tasks, 281 files), `list` with `detail,transfer` took ~2 s and with `file`
/// added ~48 s — past [`crate::api::client::REQUEST_TIMEOUT`], so every tick
/// failed and the table never filled. Even a single-task `getinfo` with `file`
/// took 7-12 s on that NAS. File lists are fetched separately, a few tasks at
/// a time, by [`task_files`], and merged by `App`.
pub const LIST_ADDITIONAL: [&str; 2] = ["detail", "transfer"];

/// Every block the model reads, for `--dump-tasks-json`: a fixture capture
/// needs the `file` shape, and a one-off debugging dump can afford the wait.
pub const DUMP_ADDITIONAL: [&str; 3] = ["detail", "transfer", "file"];

/// The block [`task_files`] asks for, and nothing else.
pub const FILES_ADDITIONAL: [&str; 1] = ["file"];

/// DSM's "no limit" sentinel for `limit`.
const NO_LIMIT: &str = "-1";

/// Query parameters for `method=list`.
///
/// `limit = None` asks for every task, which is what the TUI always wants —
/// the poller reconciles the whole list each tick, and paging would only make
/// the cursor and selection reconciliation lie.
pub fn build_list_params(
    additional: &[&str],
    offset: u32,
    limit: Option<u32>,
) -> Vec<(&'static str, String)> {
    vec![
        ("additional", additional.join(",")),
        ("offset", offset.to_string()),
        (
            "limit",
            limit.map_or_else(|| NO_LIMIT.to_string(), |l| l.to_string()),
        ),
    ]
}

/// Fetch every task on the NAS — **without file lists**; see
/// [`LIST_ADDITIONAL`]. Every task comes back with `files_loaded == false`.
pub async fn list_tasks(client: &SynoClient) -> Result<Vec<Task>> {
    let params = build_list_params(&LIST_ADDITIONAL, 0, None);
    let list: TaskList = client
        .call(DS_TASK_API, "list", DS_TASK_SUPPORTED, &params)
        .await?;
    let list = TaskList {
        tasks: without_files(list.tasks),
        ..list
    };
    tracing::debug!(
        total = list.total,
        returned = list.tasks.len(),
        "listed Download Station tasks"
    );
    Ok(list.tasks)
}

/// The raw `list` response body, for the hidden `--dump-tasks-json` flag.
///
/// This is how `tests/fixtures/task_list.json` gets captured from a real NAS,
/// so it deliberately returns the untouched body rather than anything parsed.
pub async fn list_tasks_json(client: &SynoClient) -> Result<String> {
    let params = build_list_params(&DUMP_ADDITIONAL, 0, None);
    client
        .call_text(DS_TASK_API, "list", DS_TASK_SUPPORTED, &params)
        .await
}

// ---------------------------------------------------------------------------
// Per-task operations: getinfo, pause, resume, delete
// ---------------------------------------------------------------------------

/// The `id` parameter shared by `getinfo`, `delete`, `pause` and `resume`.
///
/// **Comma-separated**, which is the Download Station v1 encoding — File
/// Station spells the same idea as a JSON array (see
/// [`crate::api::file_station::build_fs_path_params`]). Task ids are opaque
/// DSM handles like `dbid_042` and never contain a comma, so the encoding is
/// unambiguous here in a way it would not be for paths.
pub fn build_ds_id_params(ids: &[String]) -> Vec<(&'static str, String)> {
    vec![("id", ids.join(","))]
}

/// Query parameters for `method=delete`.
///
/// `force_complete=false` matters: the `true` form tells Download Station to
/// mark an unfinished task complete and *keep* what it downloaded, which is the
/// opposite of what this program is for.
pub fn build_delete_params(ids: &[String]) -> Vec<(&'static str, String)> {
    let mut params = build_ds_id_params(ids);
    params.push(("force_complete", "false".to_string()));
    params
}

/// Query parameters for `method=getinfo` with the given `additional` blocks.
pub fn build_getinfo_params(ids: &[String], additional: &[&str]) -> Vec<(&'static str, String)> {
    let mut params = build_ds_id_params(ids);
    params.push(("additional", additional.join(",")));
    params
}

/// Mark tasks parsed from a response that never asked for `file`: their empty
/// file lists are absence of an answer, not an answer.
fn without_files(tasks: Vec<Task>) -> Vec<Task> {
    tasks
        .into_iter()
        .map(|task| Task {
            files: Vec::new(),
            files_loaded: false,
            ..task
        })
        .collect()
}

/// One entry of the per-task result array that `delete` / `pause` / `resume`
/// answer with. `error` is `0` on success.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TaskOpResult {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub error: i32,
}

/// Collapse a per-task result array into one [`Result`].
///
/// The first non-zero code wins; there is nothing useful to do with the rest,
/// and the caller acts on one task at a time anyway.
///
/// ⚠️ **An empty slice is `Ok`**, which is only correct when the caller has
/// already established that the slice covers the task it asked about. Callers
/// acting on a specific id want [`check_task_result`] instead.
pub fn check_task_results(results: &[TaskOpResult]) -> Result<()> {
    match results.iter().find(|result| result.error != 0) {
        Some(failed) => Err(Error::dsm(failed.error, DS_TASK_API)),
        None => Ok(()),
    }
}

/// What the per-task result array says about **one specific id**.
///
/// The distinction from [`check_task_results`] is the whole point: DSM
/// answering `{"success": true, "data": []}` says nothing about the task that
/// was requested, and reading that as success reports a delete that did not
/// happen — by which time the *files* are already gone, so the task is left
/// pointing at nothing and the user is told it was removed. An id the NAS
/// reported nothing for is therefore a failure.
pub fn check_task_result(id: &str, results: &[TaskOpResult]) -> Result<()> {
    match results.iter().find(|result| result.id == id) {
        Some(result) => check_task_results(std::slice::from_ref(result)),
        None => Err(Error::operation_failed(format!(
            "DSM reported no result for task {id}"
        ))),
    }
}

/// Fetch the current state of specific tasks, **without file lists** — the
/// same blocks the poll asks for, so the result parses into the same shape.
///
/// Used to **confirm a pause took effect** before anything is deleted: the
/// pause call returning `error: 0` says DSM accepted the request, not that the
/// task has stopped writing. Those reads only fold status and counters, and run
/// under a bounded wait that a 7-12 s `file` block would eat most of.
pub async fn task_info(client: &SynoClient, ids: &[String]) -> Result<Vec<Task>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let params = build_getinfo_params(ids, &LIST_ADDITIONAL);
    let list: TaskList = client
        .call(DS_TASK_API, "getinfo", DS_TASK_SUPPORTED, &params)
        .await?;
    Ok(without_files(list.tasks))
}

/// Fetch the file lists of specific tasks — the half of the task record the
/// poll leaves out (see [`LIST_ADDITIONAL`]).
///
/// Answers only for the ids asked about **that DSM answered for**, matched by
/// id; an id missing from the response is simply absent from the result, and
/// stays unloaded until the next attempt.
pub async fn task_files(
    client: &SynoClient,
    ids: &[String],
) -> Result<Vec<(String, Vec<TaskFile>)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let params = build_getinfo_params(ids, &FILES_ADDITIONAL);
    let list: FilesList = client
        .call(DS_TASK_API, "getinfo", DS_TASK_SUPPORTED, &params)
        .await?;
    Ok(files_for(ids, list))
}

/// The pure half of [`task_files`]: keep each answer that names an id that was
/// asked about, once.
fn files_for(ids: &[String], list: FilesList) -> Vec<(String, Vec<TaskFile>)> {
    let mut out: Vec<(String, Vec<TaskFile>)> = Vec::new();
    for task in list.tasks {
        if ids.contains(&task.id) && !out.iter().any(|(id, _)| *id == task.id) {
            out.push((task.id, task.additional.file));
        }
    }
    out
}

/// Pause tasks. Returns the per-task results; see [`check_task_results`].
pub async fn pause_tasks(client: &SynoClient, ids: &[String]) -> Result<Vec<TaskOpResult>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let params = build_ds_id_params(ids);
    let results: Vec<TaskOpResult> = client
        .call(DS_TASK_API, "pause", DS_TASK_SUPPORTED, &params)
        .await?;
    tracing::info!(count = ids.len(), "paused Download Station tasks");
    Ok(results)
}

/// Resume tasks. Returns the per-task results; see [`check_task_results`].
///
/// The exact mirror of [`pause_tasks`] — same id encoding, same per-task result
/// array, same trap of a `success: true` envelope hiding a task that did not
/// move.
pub async fn resume_tasks(client: &SynoClient, ids: &[String]) -> Result<Vec<TaskOpResult>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let params = build_ds_id_params(ids);
    let results: Vec<TaskOpResult> = client
        .call(DS_TASK_API, "resume", DS_TASK_SUPPORTED, &params)
        .await?;
    tracing::info!(count = ids.len(), "resumed Download Station tasks");
    Ok(results)
}

/// Remove tasks from Download Station.
///
/// **This does not touch the files** — that is the entire reason this program
/// exists. The payload goes via [`crate::api::file_station::delete_paths`],
/// and it goes *first*; see `delete::plan_delete_ops` for the ordering.
pub async fn delete_tasks(client: &SynoClient, ids: &[String]) -> Result<Vec<TaskOpResult>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let params = build_delete_params(ids);
    let results: Vec<TaskOpResult> = client
        .call(DS_TASK_API, "delete", DS_TASK_SUPPORTED, &params)
        .await?;
    tracing::info!(count = ids.len(), "deleted Download Station tasks");
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::client::parse_envelope;

    #[test]
    fn list_params_encode_additional_as_a_comma_separated_string() {
        // Download Station v1 takes `a,b,c`; File Station would want a JSON
        // array here. Getting this wrong yields a task list with no detail
        // blocks rather than an error, so it is pinned.
        let params = build_list_params(&LIST_ADDITIONAL, 0, None);
        assert_eq!(
            params,
            vec![
                ("additional", "detail,transfer".to_string()),
                ("offset", "0".to_string()),
                ("limit", "-1".to_string()),
            ]
        );
    }

    #[test]
    fn an_explicit_limit_and_offset_are_passed_through() {
        assert_eq!(
            build_list_params(&DUMP_ADDITIONAL, 40, Some(20)),
            vec![
                ("additional", "detail,transfer,file".to_string()),
                ("offset", "40".to_string()),
                ("limit", "20".to_string()),
            ]
        );
    }

    #[test]
    fn the_poll_never_asks_for_the_file_block() {
        // `file` took a real NAS ~48 s to build, past the request timeout:
        // every tick failed. It is fetched per task instead (`task_files`).
        assert_eq!(LIST_ADDITIONAL, ["detail", "transfer"]);
        assert_eq!(FILES_ADDITIONAL, ["file"]);
        // The dump is a fixture capture and must keep the whole shape.
        assert_eq!(DUMP_ADDITIONAL, ["detail", "transfer", "file"]);
    }

    #[test]
    fn a_response_that_never_asked_for_files_is_marked_unloaded() {
        let task = crate::testutil::fixture_task("dbid_001");
        assert!(task.files_loaded && !task.files.is_empty());
        let [stripped] = <[Task; 1]>::try_from(without_files(vec![task])).expect("one task");
        assert!(!stripped.files_loaded);
        assert!(stripped.files.is_empty());
    }

    fn files_list(body: &str) -> FilesList {
        parse_envelope(body, DS_TASK_API).expect("a getinfo payload")
    }

    #[test]
    fn a_getinfo_with_numeric_statuses_still_yields_its_file_lists() {
        // The real DSM 7 shape: the first task's status is a string, every
        // later one a number. A `Task` parse failed the whole batch on it.
        let body = r#"{"success": true, "data": {"tasks": [
            {"id": "dbid_001", "status": "seeding", "type": "bt", "size": 10,
             "additional": {"file": [{"filename": "a.mkv", "size": 10,
                                      "priority": "normal", "wanted": true}]}},
            {"id": "dbid_002", "status": 8, "type": "bt", "size": "20",
             "additional": {"file": [{"filename": "R/b.mkv", "size": "20",
                                      "priority": "normal", "wanted": false}]}},
            {"id": "dbid_003", "status": 5, "type": "bt", "size": 0}
        ]}}"#;
        let got = files_for(
            &ids(&["dbid_001", "dbid_002", "dbid_003"]),
            files_list(body),
        );
        let names: Vec<(&str, Vec<&str>)> = got
            .iter()
            .map(|(id, files)| {
                (
                    id.as_str(),
                    files.iter().map(|f| f.filename.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                ("dbid_001", vec!["a.mkv"]),
                ("dbid_002", vec!["R/b.mkv"]),
                // An unloaded torrent sends no `file` block: an empty answer.
                ("dbid_003", vec![]),
            ]
        );
    }

    #[test]
    fn file_lists_are_kept_only_for_ids_that_were_asked_about() {
        let body = r#"{"success": true, "data": {"tasks": [
            {"id": "dbid_003", "additional": {"file": []}},
            {"id": "dbid_001", "additional": {"file": []}},
            {"id": "dbid_001", "additional": {"file": []}}
        ]}}"#;
        let got = files_for(&ids(&["dbid_001", "dbid_002"]), files_list(body));
        // dbid_003 was not asked about; dbid_002 got no answer; dbid_001 once.
        assert_eq!(got, vec![("dbid_001".to_string(), Vec::new())]);
    }

    #[test]
    fn the_supported_version_is_pinned_to_v1() {
        // The v1 string statuses are what `model::TaskStatus` parses; v2/v3
        // return numeric codes and a different `additional` shape.
        assert_eq!(DS_TASK_SUPPORTED, (1, 1));
    }

    // ---- id-taking methods -------------------------------------------------

    fn ids(items: &[&str]) -> Vec<String> {
        items.iter().map(|id| (*id).to_string()).collect()
    }

    #[test]
    fn ids_are_encoded_as_one_comma_separated_string() {
        // Download Station v1's encoding. File Station spells the same list as
        // a JSON array; see `file_station`'s cross-API test.
        assert_eq!(
            build_ds_id_params(&ids(&["dbid_001", "dbid_002", "dbid_003"])),
            vec![("id", "dbid_001,dbid_002,dbid_003".to_string())]
        );
    }

    #[test]
    fn a_single_id_carries_no_separator() {
        assert_eq!(
            build_ds_id_params(&ids(&["dbid_001"])),
            vec![("id", "dbid_001".to_string())]
        );
    }

    #[test]
    fn delete_never_asks_to_force_complete() {
        // `force_complete=true` marks an unfinished task complete and keeps
        // what it downloaded — the opposite of this program's job.
        let params = build_delete_params(&ids(&["dbid_001", "dbid_002"]));
        assert_eq!(
            params,
            vec![
                ("id", "dbid_001,dbid_002".to_string()),
                ("force_complete", "false".to_string()),
            ]
        );
    }

    #[test]
    fn getinfo_carries_the_blocks_it_is_given() {
        // `task_info` passes the poll's blocks so a task fetched to confirm a
        // pause parses with the same shape as the same task from the poller.
        assert_eq!(
            build_getinfo_params(&ids(&["dbid_001"]), &LIST_ADDITIONAL),
            vec![
                ("id", "dbid_001".to_string()),
                ("additional", "detail,transfer".to_string()),
            ]
        );
        assert_eq!(
            build_getinfo_params(&ids(&["dbid_001", "dbid_002"]), &FILES_ADDITIONAL),
            vec![
                ("id", "dbid_001,dbid_002".to_string()),
                ("additional", "file".to_string()),
            ]
        );
    }

    // ---- per-task result array ---------------------------------------------

    fn results(body: &str) -> Vec<TaskOpResult> {
        parse_envelope(body, DS_TASK_API).expect("a per-task result array")
    }

    #[test]
    fn a_successful_delete_reports_zero_for_every_task() {
        let parsed = results(
            r#"{"success": true, "data": [
                {"id": "dbid_001", "error": 0},
                {"id": "dbid_002", "error": 0}
            ]}"#,
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "dbid_001");
        check_task_results(&parsed).expect("all zero is success");
    }

    #[test]
    fn a_per_task_error_is_a_failure_even_though_the_envelope_succeeded() {
        // The trap this whole result array exists to avoid: `success: true`
        // with a task that was not deleted.
        let parsed = results(
            r#"{"success": true, "data": [
                {"id": "dbid_001", "error": 0},
                {"id": "dbid_002", "error": 544}
            ]}"#,
        );
        let err = check_task_results(&parsed).expect_err("544 is a failure");
        assert!(
            matches!(err, crate::error::Error::Dsm { code: 544, ref api } if api == DS_TASK_API),
            "{err:?}"
        );
    }

    #[test]
    fn an_empty_result_array_says_nothing_about_the_task_that_was_asked_about() {
        // `check_task_results` over an empty slice is vacuously fine — there is
        // no non-zero code in it. That is exactly why a caller acting on one id
        // must not use it: for a *delete*, "success" here means the files have
        // already gone and the task that still points at them is reported as
        // removed.
        let parsed = results(r#"{"success": true, "data": []}"#);
        assert!(parsed.is_empty());
        check_task_results(&parsed).expect("no non-zero code to find");

        let err = check_task_result("dbid_001", &parsed).expect_err("nothing was reported");
        assert!(err.to_string().contains("no result"), "{err}");
    }

    #[test]
    fn a_result_array_naming_other_tasks_is_a_failure_for_the_one_requested() {
        // The same trap one step subtler: DSM answers about a task that was not
        // asked about. Scanning for "any non-zero code" would pass.
        let parsed = results(r#"{"success": true, "data": [{"id": "dbid_999", "error": 0}]}"#);
        let err = check_task_result("dbid_001", &parsed).expect_err("wrong task");
        assert!(err.to_string().contains("no result"), "{err}");
    }

    #[test]
    fn the_matching_entry_is_the_one_that_decides() {
        let parsed = results(
            r#"{"success": true, "data": [
                {"id": "dbid_001", "error": 0},
                {"id": "dbid_002", "error": 544}
            ]}"#,
        );
        check_task_result("dbid_001", &parsed).expect("this one succeeded");
        let err = check_task_result("dbid_002", &parsed).expect_err("this one did not");
        assert!(
            matches!(err, crate::error::Error::Dsm { code: 544, .. }),
            "{err:?}"
        );
    }
}
