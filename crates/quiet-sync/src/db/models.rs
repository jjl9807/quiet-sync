//! Typed rows for the embedded schema. Migrations own composite foreign keys, check constraints and partial indexes.

use toasty::Model;

pub(super) fn models() -> toasty::ModelSet {
    toasty::models!(
        User,
        LocalAccount,
        ExternalIdentity,
        Session,
        PairKey,
        PairCode,
        Object,
        ObjectEdge,
        Library,
        LibraryCommit,
        LibraryPath,
        FileVersion,
        Export,
        ExportRoot,
    )
}

#[derive(Model)]
#[table = "users"]
#[key(user_id)]
pub struct User {
    pub user_id: String,
    #[default(String::new())]
    pub name: String,
    pub email: Option<String>,
    pub picture: Option<String>,
    #[default("active".to_owned())]
    pub state: String,
    #[default("inherit".to_owned())]
    pub quota_mode: String,
    pub quota_bytes: Option<i64>,
    #[default(0)]
    pub used_bytes: i64,
    #[default(0)]
    pub reserved_bytes: i64,
    #[default(0)]
    pub current_bytes: i64,
    #[default(0)]
    pub pending_bytes: i64,
    #[default(0)]
    pub upload_hour: i64,
    #[default(0)]
    pub upload_bytes: i64,
}

#[derive(Model)]
#[table = "local_accounts"]
#[key(user_id)]
pub struct LocalAccount {
    pub user_id: String,
    pub username: String,
    #[unique]
    pub login_key: String,
    pub password_hash: String,
}

#[derive(Model)]
#[table = "external_identities"]
#[key(kind, namespace, subject)]
pub struct ExternalIdentity {
    pub kind: String,
    pub namespace: String,
    pub subject: String,
    #[index]
    pub user_id: String,
}

#[derive(Model)]
#[table = "sessions"]
#[key(session_id)]
pub struct Session {
    pub session_id: String,
    pub user_id: String,
    pub scope: String,
    #[unique]
    pub token_digest: String,
    pub device_id: Option<String>,
    pub kind: Option<String>,
    pub platform: Option<String>,
    pub device_name: Option<String>,
    pub app_version: Option<String>,
    pub created_at: i64,
    pub last_seen_at: i64,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
}

#[derive(Model)]
#[table = "pair_keys"]
#[key(user_id)]
pub struct PairKey {
    pub user_id: String,
    #[unique]
    pub key_digest: String,
    pub rotated_at: i64,
}

#[derive(Model)]
#[table = "pair_codes"]
#[key(code_digest)]
pub struct PairCode {
    pub code_digest: String,
    pub user_id: String,
    pub expires_at: i64,
    pub used_at: Option<i64>,
}

#[derive(Model)]
#[table = "objects"]
#[key(user_id, sha)]
pub struct Object {
    pub user_id: String,
    pub sha: String,
    pub kind: String,
    pub size_bytes: i64,
    pub state: String,
    #[unique]
    pub storage_key: String,
    pub protect_until: i64,
    pub changed_at: i64,
    pub first_committed_at: Option<i64>,
    #[default(0)]
    pub active_heads: i64,
}

#[derive(Model)]
#[table = "object_edges"]
#[key(user_id, source_sha, ordinal)]
pub struct ObjectEdge {
    pub user_id: String,
    pub source_sha: String,
    pub ordinal: i64,
    pub target_sha: String,
    pub target_kind: String,
}

#[derive(Model)]
#[table = "libraries"]
#[key(user_id, library_id)]
pub struct Library {
    pub user_id: String,
    #[unique]
    pub library_id: String,
    pub name: String,
    #[default(6)]
    pub format: i32,
    pub head_sha: Option<String>,
    #[default(0)]
    pub head_seq: i64,
    #[default(0)]
    pub bytes: i64,
    #[default(0)]
    pub files: i64,
    #[default(0)]
    pub created_at: i64,
    #[default(0)]
    pub updated_at: i64,
    pub deleted_at: Option<i64>,
    pub purge_at: Option<i64>,
    #[default(0)]
    pub history_rev: i64,
}

#[derive(Model)]
#[table = "library_commits"]
#[key(user_id, library_id, seq)]
pub struct LibraryCommit {
    pub user_id: String,
    pub library_id: String,
    pub seq: i64,
    pub commit_sha: String,
    pub parent_sha: Option<String>,
    pub authored_at: i64,
    pub committed_at: i64,
    pub device_name: String,
    pub message: String,
}

#[derive(Model)]
#[table = "library_paths"]
#[key(user_id, library_id, path_id)]
pub struct LibraryPath {
    pub user_id: String,
    pub library_id: String,
    pub path_id: String,
    pub path: String,
    pub path_key: String,
    pub hidden_through: Option<i64>,
}

#[derive(Model)]
#[table = "file_versions"]
#[key(user_id, library_id, path_id, seq)]
pub struct FileVersion {
    pub user_id: String,
    pub library_id: String,
    pub path_id: String,
    pub seq: i64,
    pub file_sha: Option<String>,
    pub chunks_sha: Option<String>,
    pub size_bytes: i64,
}

#[derive(Model)]
#[table = "exports"]
#[key(user_id, export_id)]
pub struct Export {
    pub user_id: String,
    #[unique]
    pub export_id: String,
    pub state: String,
    pub history: bool,
    pub tz_offset: Option<i32>,
    #[unique]
    pub archive_key: Option<String>,
    pub bytes: Option<i64>,
    pub files: Option<i64>,
    pub created_at: i64,
    pub ready_at: Option<i64>,
    pub expires_at: Option<i64>,
    #[unique]
    pub download_digest: Option<String>,
    pub consumed_at: Option<i64>,
}

#[derive(Model)]
#[table = "export_roots"]
#[key(user_id, export_id, library_id, seq)]
pub struct ExportRoot {
    pub user_id: String,
    pub export_id: String,
    pub library_id: String,
    pub library_name: String,
    pub seq: i64,
    pub commit_sha: Option<String>,
}
