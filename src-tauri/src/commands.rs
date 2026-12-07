//! Tauri commands exposed to the React frontend.
//!
//! Keep this surface small. Never return Matrix credentials, database
//! connection secrets, device passwords, or ciphertext to the UI.

use crate::common::{app_info, AppInfo, DevicePasswordVault, SecretVault};
use crate::database::repositories::{
    AccessEventRepository, CredentialRepository, DeviceRepository, DeviceUserRepository,
    EnrollmentRepository, EnrollmentSessionRepository, SyncJobRepository, UserDeviceRepository,
    UserRepository,
};
use crate::database::{
    accept_privacy, provision, setup_status, DatabaseRuntime, DatabaseStatus, SetupStatus,
};
use crate::domains::credentials::{self, Credential, CredentialError, CredentialListFilter};
use crate::domains::devices::{self, Device, DeviceError, DiscoveredDevice};
use crate::domains::enrollments::{
    self, CardRead, CardReaderStatus, CardTestResult, DeviceEnrollmentGate,
    DeviceEnrollmentOptions, Enrollment, EnrollmentError, EnrollmentListFilter, EnrollmentSession,
};
use crate::domains::events::{
    self, AccessEvent, EventError, FetchDeviceEventsResult, PollStatus, PollTracker,
};
use crate::domains::synchronization::{
    self, RetriedSyncJob, SyncError, SyncRetryError, SyncUsersResult,
};
use crate::domains::user_devices::{self, UserDeviceAssignment, UserDeviceError, UserOnDevice};
use crate::domains::users::{self, ImportUsersResult, User, UserError, UserFacePhoto};
use crate::matrix::MatrixRuntime;
use uuid::Uuid;

#[tauri::command]
pub fn get_app_info() -> AppInfo {
    tracing::info!(command = "get_app_info", "frontend invoked rust");
    app_info()
}

#[tauri::command]
pub async fn get_database_status(
    runtime: tauri::State<'_, DatabaseRuntime>,
) -> Result<DatabaseStatus, String> {
    tracing::info!(command = "get_database_status", "frontend invoked rust");
    let runtime = DatabaseRuntime::clone(&runtime);
    Ok(runtime.status().await)
}

#[tauri::command]
pub async fn connect_database(
    runtime: tauri::State<'_, DatabaseRuntime>,
) -> Result<DatabaseStatus, String> {
    tracing::info!(command = "connect_database", "frontend invoked rust");
    let runtime = DatabaseRuntime::clone(&runtime);
    Ok(runtime.connect().await)
}

#[tauri::command]
pub fn get_setup_status() -> SetupStatus {
    tracing::info!(command = "get_setup_status", "frontend invoked rust");
    setup_status()
}

#[tauri::command]
pub fn accept_database_privacy() -> Result<SetupStatus, String> {
    tracing::info!(command = "accept_database_privacy", "frontend invoked rust");
    accept_privacy()
}

#[tauri::command]
pub async fn provision_database(
    runtime: tauri::State<'_, DatabaseRuntime>,
    engine: String,
    admin_user: Option<String>,
    admin_password: Option<String>,
) -> Result<SetupStatus, String> {
    tracing::info!(command = "provision_database", engine = %engine, "frontend invoked rust");
    let runtime = DatabaseRuntime::clone(&runtime);
    let (status, config) = provision(&engine, admin_user, admin_password).await?;
    if let Some(config) = config {
        runtime.adopt(config).await;
    }
    Ok(status)
}

#[tauri::command]
pub async fn create_user(
    runtime: tauri::State<'_, DatabaseRuntime>,
    username: String,
) -> Result<User, String> {
    tracing::info!(command = "create_user", "frontend invoked rust");
    let repo = users_repo(&runtime)?;
    users::create_user(&repo, &username)
        .await
        .map_err(user_error_to_command)
}

#[tauri::command]
pub async fn import_users(
    runtime: tauri::State<'_, DatabaseRuntime>,
    bytes: Vec<u8>,
) -> Result<ImportUsersResult, String> {
    tracing::info!(
        command = "import_users",
        bytes = bytes.len(),
        "frontend invoked rust"
    );
    let repo = users_repo(&runtime)?;
    users::import_users(&repo, &bytes)
        .await
        .map_err(user_error_to_command)
}

#[tauri::command]
pub async fn register_user(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_user_id: String,
    username: String,
    short_name: String,
    full_name: String,
    reference_id: String,
    active: bool,
) -> Result<User, String> {
    tracing::info!(command = "register_user", "frontend invoked rust");
    let repo = users_repo(&runtime)?;
    users::register_user(
        &repo,
        &matrix_user_id,
        &username,
        &short_name,
        &full_name,
        &reference_id,
        active,
    )
    .await
    .map_err(user_error_to_command)
}

/// Display picture for one open person. The people list does not include it.
#[tauri::command]
pub async fn get_user_face_photo(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<Option<UserFacePhoto>, String> {
    tracing::info!(command = "get_user_face_photo", user_id = %id, "frontend invoked rust");
    let repo = users_repo(&runtime)?;
    users::face_photo(&repo, id)
        .await
        .map_err(user_error_to_command)
}

#[tauri::command]
pub async fn list_users(runtime: tauri::State<'_, DatabaseRuntime>) -> Result<Vec<User>, String> {
    tracing::info!(command = "list_users", "frontend invoked rust");
    let repo = users_repo(&runtime)?;
    users::list_users(&repo)
        .await
        .map_err(user_error_to_command)
}

#[tauri::command]
pub async fn update_user(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
    username: String,
) -> Result<User, String> {
    tracing::info!(command = "update_user", user_id = %id, "frontend invoked rust");
    let repo = users_repo(&runtime)?;
    users::update_user(&repo, id, &username)
        .await
        .map_err(user_error_to_command)
}

#[tauri::command]
pub async fn activate_user(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<User, String> {
    tracing::info!(command = "activate_user", user_id = %id, "frontend invoked rust");
    let repo = users_repo(&runtime)?;
    users::activate_user(&repo, id)
        .await
        .map_err(user_error_to_command)
}

#[tauri::command]
pub async fn delete_user(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
    id: Uuid,
) -> Result<(), String> {
    tracing::info!(command = "delete_user", user_id = %id, "frontend invoked rust");
    let users = users_repo(&runtime)?;
    let devices = devices_repo(&runtime)?;
    let device_users = device_users_repo(&runtime)?;
    let assignments = user_devices_repo(&runtime)?;
    let credentials = credentials_repo(&runtime)?;
    let enrollments = enrollments_repo(&runtime)?;
    let sessions = enrollment_sessions_repo(&runtime)?;
    let jobs = sync_jobs_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    let matrix = matrix_runtime
        .adapter()
        .ok_or_else(|| "MATRIX_UNREACHABLE".to_string())?;
    users::delete_user(
        &users,
        &devices,
        &device_users,
        &assignments,
        &credentials,
        &enrollments,
        &sessions,
        &jobs,
        &vault,
        &matrix,
        id,
    )
    .await
    .map_err(user_error_to_command)
}

#[tauri::command]
pub async fn deactivate_user(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<User, String> {
    tracing::info!(command = "deactivate_user", user_id = %id, "frontend invoked rust");
    let repo = users_repo(&runtime)?;
    users::deactivate_user(&repo, id)
        .await
        .map_err(user_error_to_command)
}

#[tauri::command]
pub async fn list_user_devices(
    runtime: tauri::State<'_, DatabaseRuntime>,
    user_id: Uuid,
) -> Result<Vec<UserDeviceAssignment>, String> {
    tracing::info!(command = "list_user_devices", user_id = %user_id, "frontend invoked rust");
    let users = users_repo(&runtime)?;
    let assignments = user_devices_repo(&runtime)?;
    user_devices::list_user_devices(&users, &assignments, user_id)
        .await
        .map_err(user_device_error_to_command)
}

#[tauri::command]
pub async fn list_users_for_device(
    runtime: tauri::State<'_, DatabaseRuntime>,
    device_id: Uuid,
) -> Result<Vec<UserOnDevice>, String> {
    tracing::info!(
        command = "list_users_for_device",
        device_id = %device_id,
        "frontend invoked rust"
    );
    let devices = devices_repo(&runtime)?;
    let assignments = user_devices_repo(&runtime)?;
    user_devices::list_users_for_device(&devices, &assignments, device_id)
        .await
        .map_err(user_device_error_to_command)
}

#[tauri::command]
pub async fn assign_user_device(
    runtime: tauri::State<'_, DatabaseRuntime>,
    user_id: Uuid,
    device_id: Uuid,
) -> Result<UserDeviceAssignment, String> {
    tracing::info!(
        command = "assign_user_device",
        user_id = %user_id,
        device_id = %device_id,
        "frontend invoked rust"
    );
    let users = users_repo(&runtime)?;
    let devices = devices_repo(&runtime)?;
    let assignments = user_devices_repo(&runtime)?;
    user_devices::assign_user_device(&users, &devices, &assignments, user_id, device_id)
        .await
        .map_err(user_device_error_to_command)
}

#[tauri::command]
pub async fn remove_user_device(
    runtime: tauri::State<'_, DatabaseRuntime>,
    user_id: Uuid,
    device_id: Uuid,
) -> Result<(), String> {
    tracing::info!(
        command = "remove_user_device",
        user_id = %user_id,
        device_id = %device_id,
        "frontend invoked rust"
    );
    let assignments = user_devices_repo(&runtime)?;
    user_devices::remove_user_device(&assignments, user_id, device_id)
        .await
        .map_err(user_device_error_to_command)
}

#[tauri::command]
pub async fn sync_assigned_users(
    runtime: tauri::State<'_, DatabaseRuntime>,
    device_id: Uuid,
    user_ids: Vec<Uuid>,
) -> Result<SyncUsersResult, String> {
    tracing::info!(
        command = "sync_assigned_users",
        device_id = %device_id,
        users = user_ids.len(),
        "frontend invoked rust"
    );
    let users = users_repo(&runtime)?;
    let devices = devices_repo(&runtime)?;
    let assignments = user_devices_repo(&runtime)?;
    let mappings = device_users_repo(&runtime)?;
    let enrollments = enrollments_repo(&runtime)?;
    let credentials = credentials_repo(&runtime)?;
    let jobs = sync_jobs_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    synchronization::sync_assigned_users(
        &users,
        &devices,
        &assignments,
        &mappings,
        &enrollments,
        &credentials,
        &jobs,
        &vault,
        device_id,
        &user_ids,
    )
    .await
    .map_err(sync_error_to_command)
}

/// Requeue one failed sync job on the same row.
///
/// Auth: local operator command, same as `sync_assigned_users`. Application
/// login is not implemented, so this does not accept a role or session from
/// the UI. Stored: the existing job returns to `pending` and its claim
/// generation increases. Audit: a structured log of the job, device, user,
/// and operation. There is no audit table. The worker performs any Matrix
/// write later. A previous timeout is not treated as proof the device
/// rejected the write.
#[tauri::command]
pub async fn retry_sync_job(
    runtime: tauri::State<'_, DatabaseRuntime>,
    job_id: Uuid,
) -> Result<RetriedSyncJob, String> {
    tracing::info!(command = "retry_sync_job", job_id = %job_id, "frontend invoked rust");
    let users = users_repo(&runtime)?;
    let devices = devices_repo(&runtime)?;
    let assignments = user_devices_repo(&runtime)?;
    let mappings = device_users_repo(&runtime)?;
    let enrollments = enrollments_repo(&runtime)?;
    let credentials = credentials_repo(&runtime)?;
    let jobs = sync_jobs_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    synchronization::retry_sync_job(
        &jobs,
        &users,
        &devices,
        &assignments,
        &mappings,
        &enrollments,
        &credentials,
        &vault,
        job_id,
        chrono::Utc::now(),
    )
    .await
    .map_err(retry_error_to_command)
}

#[tauri::command]
pub async fn scan_matrix_devices(
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
) -> Result<Vec<DiscoveredDevice>, String> {
    tracing::info!(command = "scan_matrix_devices", "frontend invoked rust");
    let matrix = matrix_runtime
        .adapter()
        .ok_or_else(|| "MATRIX_UNREACHABLE".to_string())?;
    Ok(devices::scan_local_matrix_devices(&matrix).await)
}

#[tauri::command]
pub async fn create_device(
    runtime: tauri::State<'_, DatabaseRuntime>,
    device_name: String,
    host: String,
    port: Option<i32>,
    mac_address: Option<String>,
    username: String,
    password: String,
) -> Result<Device, String> {
    tracing::info!(command = "create_device", "frontend invoked rust");
    let repo = devices_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    devices::create_device(
        &repo,
        &vault,
        &device_name,
        &host,
        port,
        mac_address.as_deref(),
        &username,
        &password,
    )
    .await
    .map_err(device_error_to_command)
}

#[tauri::command]
pub async fn list_devices(
    runtime: tauri::State<'_, DatabaseRuntime>,
) -> Result<Vec<Device>, String> {
    tracing::info!(command = "list_devices", "frontend invoked rust");
    let repo = devices_repo(&runtime)?;
    devices::list_devices(&repo)
        .await
        .map_err(device_error_to_command)
}

#[tauri::command]
pub async fn update_device(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
    device_name: String,
    host: String,
    port: i32,
    mac_address: Option<String>,
    username: String,
) -> Result<Device, String> {
    tracing::info!(command = "update_device", device_id = %id, "frontend invoked rust");
    let repo = devices_repo(&runtime)?;
    devices::update_device(
        &repo,
        id,
        &device_name,
        &host,
        port,
        mac_address.as_deref(),
        &username,
    )
    .await
    .map_err(device_error_to_command)
}

#[tauri::command]
pub async fn activate_device(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<Device, String> {
    tracing::info!(command = "activate_device", device_id = %id, "frontend invoked rust");
    let repo = devices_repo(&runtime)?;
    devices::activate_device(&repo, id)
        .await
        .map_err(device_error_to_command)
}

#[tauri::command]
pub async fn deactivate_device(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<Device, String> {
    tracing::info!(command = "deactivate_device", device_id = %id, "frontend invoked rust");
    let repo = devices_repo(&runtime)?;
    devices::deactivate_device(&repo, id)
        .await
        .map_err(device_error_to_command)
}

#[tauri::command]
pub async fn set_device_password(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
    password: String,
) -> Result<Device, String> {
    tracing::info!(command = "set_device_password", device_id = %id, "frontend invoked rust");
    let repo = devices_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    devices::set_device_password(&repo, &vault, id, &password)
        .await
        .map_err(device_error_to_command)
}

#[tauri::command]
pub async fn test_device_connection(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
    id: Uuid,
) -> Result<Device, String> {
    tracing::info!(
        command = "test_device_connection",
        device_id = %id,
        "frontend invoked rust"
    );
    let repo = devices_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    let matrix = matrix_runtime
        .adapter()
        .ok_or_else(|| "DEVICE_OFFLINE".to_string())?;
    devices::test_device_connection(&repo, &vault, &matrix, id)
        .await
        .map_err(device_error_to_command)
}

#[tauri::command]
pub async fn create_credential(
    runtime: tauri::State<'_, DatabaseRuntime>,
    user_id: Uuid,
    credential_type: String,
    value: String,
) -> Result<Credential, String> {
    tracing::info!(
        command = "create_credential",
        user_id = %user_id,
        credential_type = %credential_type,
        "frontend invoked rust"
    );
    let credentials = credentials_repo(&runtime)?;
    let users = users_repo(&runtime)?;
    let vault = SecretVault::open().map_err(credential_secret_error)?;
    credentials::create_credential(
        &credentials,
        &users,
        &vault,
        user_id,
        &credential_type,
        &value,
    )
    .await
    .map_err(credential_error_to_command)
}

#[tauri::command]
pub async fn list_credentials(
    runtime: tauri::State<'_, DatabaseRuntime>,
    user_id: Option<Uuid>,
    credential_type: Option<String>,
    status: Option<String>,
) -> Result<Vec<Credential>, String> {
    tracing::info!(command = "list_credentials", "frontend invoked rust");
    let credentials = credentials_repo(&runtime)?;
    let filter = CredentialListFilter {
        user_id,
        credential_type: credential_type
            .as_deref()
            .map(credentials::CredentialType::parse)
            .transpose()
            .map_err(credential_error_to_command)?,
        status: status
            .as_deref()
            .map(credentials::CredentialStatus::parse)
            .transpose()
            .map_err(credential_error_to_command)?,
    };
    credentials::list_credentials(&credentials, filter)
        .await
        .map_err(credential_error_to_command)
}

#[tauri::command]
pub async fn get_credential(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<Credential, String> {
    tracing::info!(command = "get_credential", credential_id = %id, "frontend invoked rust");
    let credentials = credentials_repo(&runtime)?;
    credentials::get_credential(&credentials, id)
        .await
        .map_err(credential_error_to_command)
}

#[tauri::command]
pub async fn update_credential(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
    value: Option<String>,
) -> Result<Credential, String> {
    tracing::info!(command = "update_credential", credential_id = %id, "frontend invoked rust");
    let credentials = credentials_repo(&runtime)?;
    match value {
        Some(value) if !value.is_empty() => {
            let vault = SecretVault::open().map_err(credential_secret_error)?;
            credentials::update_credential_value(&credentials, &vault, id, &value)
                .await
                .map_err(credential_error_to_command)
        }
        Some(_) => Err(credential_error_to_command(CredentialError::InvalidValue)),
        None => credentials::get_credential(&credentials, id)
            .await
            .map_err(credential_error_to_command),
    }
}

#[tauri::command]
pub async fn set_credential_status(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
    status: String,
) -> Result<Credential, String> {
    tracing::info!(
        command = "set_credential_status",
        credential_id = %id,
        "frontend invoked rust"
    );
    let credentials = credentials_repo(&runtime)?;
    credentials::set_credential_status(&credentials, id, &status)
        .await
        .map_err(credential_error_to_command)
}

#[tauri::command]
pub async fn create_enrollment(
    runtime: tauri::State<'_, DatabaseRuntime>,
    user_id: Uuid,
    credential_id: Uuid,
    device_id: Uuid,
) -> Result<Enrollment, String> {
    tracing::info!(
        command = "create_enrollment",
        user_id = %user_id,
        credential_id = %credential_id,
        device_id = %device_id,
        "frontend invoked rust"
    );
    let enrollments = enrollments_repo(&runtime)?;
    let users = users_repo(&runtime)?;
    let credentials = credentials_repo(&runtime)?;
    let devices = devices_repo(&runtime)?;
    enrollments::create_enrollment(
        &enrollments,
        &users,
        &credentials,
        &devices,
        user_id,
        credential_id,
        device_id,
    )
    .await
    .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn list_enrollments(
    runtime: tauri::State<'_, DatabaseRuntime>,
    user_id: Option<Uuid>,
    device_id: Option<Uuid>,
    credential_id: Option<Uuid>,
    status: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Vec<Enrollment>, String> {
    tracing::info!(command = "list_enrollments", "frontend invoked rust");
    let enrollments = enrollments_repo(&runtime)?;
    let filter = EnrollmentListFilter {
        user_id,
        device_id,
        credential_id,
        status: status
            .as_deref()
            .map(enrollments::EnrollmentStatus::parse)
            .transpose()
            .map_err(enrollment_error_to_command)?,
        limit,
        offset,
    };
    enrollments::list_enrollments(&enrollments, filter)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn get_enrollment(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<Enrollment, String> {
    tracing::info!(command = "get_enrollment", enrollment_id = %id, "frontend invoked rust");
    let enrollments = enrollments_repo(&runtime)?;
    enrollments::get_enrollment(&enrollments, id)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn cancel_enrollment(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<Enrollment, String> {
    tracing::info!(command = "cancel_enrollment", enrollment_id = %id, "frontend invoked rust");
    let enrollments = enrollments_repo(&runtime)?;
    enrollments::cancel_enrollment(&enrollments, id)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn revoke_enrollment(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<Enrollment, String> {
    tracing::info!(command = "revoke_enrollment", enrollment_id = %id, "frontend invoked rust");
    let enrollments = enrollments_repo(&runtime)?;
    enrollments::revoke_enrollment(&enrollments, id)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn retry_enrollment(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<Enrollment, String> {
    tracing::info!(command = "retry_enrollment", enrollment_id = %id, "frontend invoked rust");
    let enrollments = enrollments_repo(&runtime)?;
    enrollments::retry_enrollment(&enrollments, id)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn device_enrollment_options(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
    device_id: Uuid,
) -> Result<DeviceEnrollmentOptions, String> {
    tracing::info!(
        command = "device_enrollment_options",
        device_id = %device_id,
        "frontend invoked rust"
    );
    let devices = devices_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    let matrix = matrix_runtime
        .adapter()
        .ok_or_else(|| "DEVICE_OFFLINE".to_string())?;
    enrollments::device_enrollment_options(&devices, &vault, &matrix, device_id)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn enroll_on_device(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
    gate: tauri::State<'_, DeviceEnrollmentGate>,
    device_id: Uuid,
    user_id: Uuid,
    enroll_type: String,
) -> Result<Enrollment, String> {
    tracing::info!(
        command = "enroll_on_device",
        device_id = %device_id,
        user_id = %user_id,
        enroll_type = %enroll_type,
        "frontend invoked rust"
    );
    let sessions = enrollment_sessions_repo(&runtime)?;
    let enrollments = enrollments_repo(&runtime)?;
    let users = users_repo(&runtime)?;
    let credentials = credentials_repo(&runtime)?;
    let devices = devices_repo(&runtime)?;
    let assignments = user_devices_repo(&runtime)?;
    let device_users = device_users_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    let matrix = matrix_runtime
        .adapter()
        .ok_or_else(|| "DEVICE_OFFLINE".to_string())?;
    let pool = enrollment_pool(&runtime)?;
    enrollments::enroll_on_device(
        &sessions,
        &enrollments,
        &users,
        &credentials,
        &devices,
        &assignments,
        &device_users,
        &vault,
        &matrix,
        &gate,
        pool,
        device_id,
        user_id,
        &enroll_type,
    )
    .await
    .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn start_device_enrollment(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
    gate: tauri::State<'_, DeviceEnrollmentGate>,
    device_id: Uuid,
    user_id: Uuid,
    enroll_type: String,
) -> Result<EnrollmentSession, String> {
    tracing::info!(
        command = "start_device_enrollment",
        device_id = %device_id,
        user_id = %user_id,
        enroll_type = %enroll_type,
        "frontend invoked rust"
    );
    let sessions = enrollment_sessions_repo(&runtime)?;
    let users = users_repo(&runtime)?;
    let devices = devices_repo(&runtime)?;
    let assignments = user_devices_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    let matrix = matrix_runtime
        .adapter()
        .ok_or_else(|| "DEVICE_OFFLINE".to_string())?;
    let pool = enrollment_pool(&runtime)?;
    let prepared = enrollments::prepare_device_enrollment(
        &sessions,
        &users,
        &devices,
        &assignments,
        &vault,
        &matrix,
        &gate,
        device_id,
        user_id,
        &enroll_type,
    )
    .await
    .map_err(enrollment_error_to_command)?;
    let session = prepared.session.clone();
    let session_id = prepared.session.id;
    let guard = prepared.guard;
    let matrix = matrix.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(error) =
            enrollments::execute_device_enrollment(pool, guard, session_id, matrix).await
        {
            tracing::info!(
                enrollment_id = %session_id,
                result = %error,
                "device enrollment finished"
            );
        }
    });
    Ok(session)
}

#[tauri::command]
pub async fn get_device_enrollment_session(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<EnrollmentSession, String> {
    tracing::info!(
        command = "get_device_enrollment_session",
        enrollment_id = %id,
        "frontend invoked rust"
    );
    let sessions = enrollment_sessions_repo(&runtime)?;
    let credentials = credentials_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    enrollments::get_enrollment_session(&sessions, &credentials, &vault, id)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn cancel_device_enrollment_session(
    runtime: tauri::State<'_, DatabaseRuntime>,
    id: Uuid,
) -> Result<EnrollmentSession, String> {
    tracing::info!(
        command = "cancel_device_enrollment_session",
        enrollment_id = %id,
        "frontend invoked rust"
    );
    let sessions = enrollment_sessions_repo(&runtime)?;
    let credentials = credentials_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    enrollments::cancel_enrollment_session(&sessions, &credentials, &vault, id)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn read_card(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
    device_id: Uuid,
) -> Result<CardRead, String> {
    tracing::info!(command = "read_card", device_id = %device_id, "frontend invoked rust");
    let devices = devices_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    let matrix = matrix_runtime
        .adapter()
        .ok_or_else(|| "DEVICE_OFFLINE".to_string())?;
    enrollments::read_card(&devices, &vault, &matrix, device_id)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn get_card_reader_status(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
    device_id: Uuid,
) -> Result<CardReaderStatus, String> {
    tracing::info!(
        command = "get_card_reader_status",
        device_id = %device_id,
        "frontend invoked rust"
    );
    let devices = devices_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    let matrix = matrix_runtime
        .adapter()
        .ok_or_else(|| "DEVICE_OFFLINE".to_string())?;
    enrollments::card_reader_status(&devices, &vault, &matrix, device_id)
        .await
        .map_err(enrollment_error_to_command)
}

#[tauri::command]
pub async fn test_card(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
    device_id: Uuid,
) -> Result<CardTestResult, String> {
    tracing::info!(command = "test_card", device_id = %device_id, "frontend invoked rust");
    let devices = devices_repo(&runtime)?;
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command)?;
    let matrix = matrix_runtime
        .adapter()
        .ok_or_else(|| "DEVICE_OFFLINE".to_string())?;
    enrollments::test_card(&devices, &vault, &matrix, device_id)
        .await
        .map_err(enrollment_error_to_command)
}

fn device_users_repo(runtime: &DatabaseRuntime) -> Result<DeviceUserRepository, String> {
    let pool = runtime
        .pool()
        .ok_or_else(|| sync_error_to_command(SyncError::Unavailable))?;
    Ok(DeviceUserRepository::new(pool))
}

fn user_devices_repo(runtime: &DatabaseRuntime) -> Result<UserDeviceRepository, String> {
    let pool = runtime
        .pool()
        .ok_or_else(|| user_device_error_to_command(UserDeviceError::Unavailable))?;
    Ok(UserDeviceRepository::new(pool))
}

fn users_repo(runtime: &DatabaseRuntime) -> Result<UserRepository, String> {
    let pool = runtime
        .pool()
        .ok_or_else(|| user_error_to_command(UserError::Unavailable))?;
    Ok(UserRepository::new(pool))
}

#[tauri::command]
pub async fn list_access_events(
    runtime: tauri::State<'_, DatabaseRuntime>,
    device_id: Option<Uuid>,
    limit: Option<i64>,
) -> Result<Vec<AccessEvent>, String> {
    tracing::info!(command = "list_access_events", "frontend invoked rust");
    let pool = event_pool(&runtime)?;
    events::list_access_events(&AccessEventRepository::new(pool), device_id, limit)
        .await
        .map_err(event_error_to_command)
}

#[tauri::command]
pub async fn fetch_device_events(
    runtime: tauri::State<'_, DatabaseRuntime>,
    matrix_runtime: tauri::State<'_, MatrixRuntime>,
    gate: tauri::State<'_, DeviceEnrollmentGate>,
    tracker: tauri::State<'_, PollTracker>,
    device_id: Uuid,
) -> Result<FetchDeviceEventsResult, String> {
    tracing::info!(
        command = "fetch_device_events",
        device_id = %device_id,
        "frontend invoked rust"
    );
    if !tracker.try_claim(device_id) {
        return Err(event_error_to_command(EventError::DeviceBusy));
    }
    let pool = event_pool(&runtime);
    let vault = DevicePasswordVault::open().map_err(secret_error_to_command);
    let matrix = matrix_runtime.adapter();
    let result = match (pool, vault, matrix) {
        (Ok(pool), Ok(vault), Some(matrix)) => events::fetch_device_events(
            &DeviceRepository::new(pool.clone()),
            &AccessEventRepository::new(pool.clone()),
            &DeviceUserRepository::new(pool),
            &vault,
            &matrix,
            &gate,
            device_id,
        )
        .await
        .map_err(event_error_to_command),
        (Err(error), _, _) => Err(error),
        (_, Err(error), _) => Err(error),
        (_, _, None) => Err(EventError::Offline.to_string()),
    };
    tracker.release(device_id);
    result
}

#[tauri::command]
pub fn get_poll_status(
    runtime: tauri::State<'_, DatabaseRuntime>,
    tracker: tauri::State<'_, PollTracker>,
) -> PollStatus {
    if let Some(pool) = runtime.pool() {
        let idle = u32::try_from(pool.num_idle()).unwrap_or(u32::MAX);
        tracker.set_pool(pool.size().saturating_sub(idle), idle);
    }
    tracker.snapshot()
}

fn event_pool(runtime: &DatabaseRuntime) -> Result<crate::database::DbPool, String> {
    runtime
        .pool()
        .ok_or_else(|| event_error_to_command(EventError::Unavailable))
}

fn event_error_to_command(error: EventError) -> String {
    error.to_string()
}

fn devices_repo(runtime: &DatabaseRuntime) -> Result<DeviceRepository, String> {
    let pool = runtime
        .pool()
        .ok_or_else(|| device_error_to_command(DeviceError::Unavailable))?;
    Ok(DeviceRepository::new(pool))
}

fn credentials_repo(runtime: &DatabaseRuntime) -> Result<CredentialRepository, String> {
    let pool = runtime
        .pool()
        .ok_or_else(|| credential_error_to_command(CredentialError::Unavailable))?;
    Ok(CredentialRepository::new(pool))
}

fn enrollment_sessions_repo(
    runtime: &DatabaseRuntime,
) -> Result<EnrollmentSessionRepository, String> {
    let pool = enrollment_pool(runtime)?;
    Ok(EnrollmentSessionRepository::new(pool))
}

fn enrollment_pool(runtime: &DatabaseRuntime) -> Result<crate::database::DbPool, String> {
    runtime
        .pool()
        .ok_or_else(|| enrollment_error_to_command(EnrollmentError::Unavailable))
}

fn sync_jobs_repo(runtime: &DatabaseRuntime) -> Result<SyncJobRepository, String> {
    let pool = runtime
        .pool()
        .ok_or_else(|| sync_error_to_command(SyncError::Unavailable))?;
    Ok(SyncJobRepository::new(pool))
}

fn enrollments_repo(runtime: &DatabaseRuntime) -> Result<EnrollmentRepository, String> {
    let pool = runtime
        .pool()
        .ok_or_else(|| enrollment_error_to_command(EnrollmentError::Unavailable))?;
    Ok(EnrollmentRepository::new(pool))
}

fn sync_error_to_command(error: SyncError) -> String {
    error.to_string()
}

fn retry_error_to_command(error: SyncRetryError) -> String {
    error.to_string()
}

fn user_device_error_to_command(error: UserDeviceError) -> String {
    error.to_string()
}

fn user_error_to_command(error: UserError) -> String {
    error.to_string()
}

fn device_error_to_command(error: DeviceError) -> String {
    error.to_string()
}

fn credential_error_to_command(error: CredentialError) -> String {
    error.to_string()
}

fn enrollment_error_to_command(error: EnrollmentError) -> String {
    error.to_string()
}

fn secret_error_to_command(error: crate::common::SecretError) -> String {
    match error {
        crate::common::SecretError::Unavailable => DeviceError::SecretUnavailable.to_string(),
        crate::common::SecretError::Corrupt => DeviceError::SecretCorrupt.to_string(),
    }
}

fn credential_secret_error(error: crate::common::SecretError) -> String {
    match error {
        crate::common::SecretError::Unavailable => CredentialError::SecretUnavailable.to_string(),
        crate::common::SecretError::Corrupt => CredentialError::SecretCorrupt.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        credential_error_to_command, credential_secret_error, device_error_to_command,
        enrollment_error_to_command, get_app_info, retry_error_to_command, secret_error_to_command,
        sync_error_to_command, user_device_error_to_command, user_error_to_command,
    };
    use crate::common::AppInfo;
    use crate::domains::credentials::{
        Credential, CredentialError, CredentialStatus, CredentialType,
    };
    use crate::domains::devices::{ConnectionStatus, Device, DeviceError, DeviceStatus};
    use crate::domains::enrollments::EnrollmentError;
    use crate::domains::synchronization::{SyncError, SyncRetryError};
    use crate::domains::user_devices::UserDeviceError;
    use crate::domains::users::UserError;
    use chrono::Utc;
    use tauri::ipc::{CallbackFn, InvokeBody};
    use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};
    use tauri::webview::InvokeRequest;
    use tauri::WebviewWindowBuilder;
    use uuid::Uuid;

    #[test]
    fn user_errors_are_stable_codes_not_sql() {
        assert_eq!(
            user_error_to_command(UserError::InvalidUsername),
            "USER_INVALID_USERNAME"
        );
        assert_eq!(user_error_to_command(UserError::NotFound), "USER_NOT_FOUND");
        assert_eq!(
            user_error_to_command(UserError::Unavailable),
            "DATABASE_UNAVAILABLE"
        );
        assert_eq!(
            user_error_to_command(UserError::MatrixOperationBusy),
            "USER_MATRIX_OPERATION_BUSY"
        );
        assert_eq!(
            user_error_to_command(UserError::MatrixOperationStale),
            "USER_MATRIX_OPERATION_STALE"
        );
        assert_eq!(
            user_error_to_command(UserError::InvalidId),
            "USER_INVALID_ID"
        );
        assert_eq!(
            user_error_to_command(UserError::DuplicateId),
            "USER_DUPLICATE_ID"
        );
        assert_eq!(
            user_error_to_command(UserError::DuplicateReference),
            "USER_DUPLICATE_REFERENCE"
        );
        assert!(!user_error_to_command(UserError::Unavailable).contains("postgres://"));
    }

    #[test]
    fn user_device_errors_are_stable_codes() {
        assert_eq!(
            user_device_error_to_command(UserDeviceError::UserNotFound),
            "USER_NOT_FOUND"
        );
        assert_eq!(
            user_device_error_to_command(UserDeviceError::DeviceNotFound),
            "DEVICE_NOT_FOUND"
        );
        assert_eq!(
            user_device_error_to_command(UserDeviceError::Duplicate),
            "USER_DEVICE_DUPLICATE"
        );
        assert_eq!(
            user_device_error_to_command(UserDeviceError::NotFound),
            "USER_DEVICE_NOT_FOUND"
        );
        assert_eq!(
            user_device_error_to_command(UserDeviceError::Unavailable),
            "DATABASE_UNAVAILABLE"
        );
    }

    #[test]
    fn sync_errors_are_stable_codes_without_secrets() {
        assert_eq!(
            sync_error_to_command(SyncError::DeviceInactive),
            "DEVICE_INACTIVE"
        );
        assert_eq!(sync_error_to_command(SyncError::NoUsers), "SYNC_NO_USERS");
        assert_eq!(
            sync_error_to_command(SyncError::SecretUnavailable),
            "DEVICE_SECRET_UNAVAILABLE"
        );
        assert_eq!(
            sync_error_to_command(SyncError::SecretCorrupt),
            "DEVICE_SECRET_CORRUPT"
        );
        let message = sync_error_to_command(SyncError::Unavailable);
        assert_eq!(message, "DATABASE_UNAVAILABLE");
        assert!(!message.contains("postgres://"));
        assert!(!message.to_lowercase().contains("password"));
        assert_eq!(
            retry_error_to_command(SyncRetryError::NotFailed),
            "SYNC_JOB_NOT_FAILED"
        );
        assert_eq!(
            retry_error_to_command(SyncRetryError::Unsupported),
            "SYNC_OPERATION_UNSUPPORTED"
        );
        let retry = retry_error_to_command(SyncRetryError::Unavailable);
        assert_eq!(retry, "DATABASE_UNAVAILABLE");
        assert!(!retry.contains("91827364"));
        assert!(!retry.to_lowercase().contains("password"));
    }

    #[test]
    fn device_errors_are_stable_codes_without_secrets() {
        assert_eq!(
            device_error_to_command(DeviceError::InvalidHost),
            "DEVICE_INVALID_HOST"
        );
        assert_eq!(
            device_error_to_command(DeviceError::Duplicate),
            "DEVICE_DUPLICATE"
        );
        assert_eq!(
            device_error_to_command(DeviceError::AuthFailed),
            "DEVICE_AUTH_FAILED"
        );
        let message = device_error_to_command(DeviceError::SecretUnavailable);
        assert_eq!(message, "DEVICE_SECRET_UNAVAILABLE");
        assert!(!message.to_lowercase().contains("password"));
        assert!(!message.contains("ciphertext"));
        assert_eq!(
            device_error_to_command(DeviceError::SecretCorrupt),
            "DEVICE_SECRET_CORRUPT"
        );
        assert_eq!(
            secret_error_to_command(crate::common::SecretError::Corrupt),
            "DEVICE_SECRET_CORRUPT"
        );
        assert_eq!(
            secret_error_to_command(crate::common::SecretError::Unavailable),
            "DEVICE_SECRET_UNAVAILABLE"
        );
    }

    #[test]
    fn credential_errors_are_stable_and_omit_secrets() {
        assert_eq!(
            credential_error_to_command(CredentialError::InvalidType),
            "CREDENTIAL_INVALID_TYPE"
        );
        assert_eq!(
            credential_error_to_command(CredentialError::UserNotFound),
            "USER_NOT_FOUND"
        );
        assert_eq!(
            credential_error_to_command(CredentialError::Duplicate),
            "CREDENTIAL_DUPLICATE"
        );
        let message = credential_error_to_command(CredentialError::SecretUnavailable);
        assert_eq!(message, "CREDENTIAL_SECRET_UNAVAILABLE");
        assert!(!message.to_lowercase().contains("pin"));
        assert!(!message.contains("ciphertext"));
        assert_eq!(
            credential_secret_error(crate::common::SecretError::Corrupt),
            "CREDENTIAL_SECRET_CORRUPT"
        );
    }

    #[test]
    fn enrollment_errors_are_stable_codes() {
        assert_eq!(
            enrollment_error_to_command(EnrollmentError::Duplicate),
            "ENROLLMENT_DUPLICATE"
        );
        assert_eq!(
            enrollment_error_to_command(EnrollmentError::InvalidTransition),
            "ENROLLMENT_INVALID_TRANSITION"
        );
        assert_eq!(
            enrollment_error_to_command(EnrollmentError::CredentialOwnership),
            "ENROLLMENT_CREDENTIAL_OWNERSHIP"
        );
        assert_eq!(
            enrollment_error_to_command(EnrollmentError::DeviceNotFound),
            "DEVICE_NOT_FOUND"
        );
        assert_eq!(
            enrollment_error_to_command(EnrollmentError::DeletionInProgress),
            "ENROLLMENT_DELETION_IN_PROGRESS"
        );
        assert_eq!(
            enrollment_error_to_command(EnrollmentError::MatrixOperationBusy),
            "ENROLLMENT_MATRIX_OPERATION_BUSY"
        );
        assert_eq!(
            enrollment_error_to_command(EnrollmentError::MatrixOperationStale),
            "ENROLLMENT_MATRIX_OPERATION_STALE"
        );
    }

    #[test]
    fn credential_serde_never_includes_secret_fields() {
        let credential = Credential {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            user_name: "Ada".into(),
            credential_type: CredentialType::Pin,
            status: CredentialStatus::Active,
            masked_value: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let json = serde_json::to_string(&credential).expect("json");
        assert!(!json.contains("password"));
        assert!(!json.contains("ciphertext"));
        assert!(!json.contains("digest"));
        assert!(!json.contains("\"value\":"));
        assert!(json.contains("credentialType"));
        assert!(json.contains("maskedValue") || !json.contains("1234"));
    }

    #[test]
    fn device_serde_never_includes_password_fields() {
        let device = Device {
            id: Uuid::new_v4(),
            device_name: "Lobby".into(),
            host: "10.0.0.5".into(),
            port: 80,
            mac_address: None,
            device_model: None,
            username: "admin".into(),
            status: DeviceStatus::Active,
            connection_status: ConnectionStatus::Unknown,
            last_seen_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let json = serde_json::to_string(&device).expect("json");
        assert!(!json.contains("password"));
        assert!(!json.contains("ciphertext"));
        assert!(json.contains("connectionStatus"));
    }

    #[test]
    fn get_app_info_returns_foundation_metadata() {
        let info = get_app_info();
        assert_eq!(info.name, "Vsmart Sync");
        assert_eq!(info.version, "0.1.0");
        assert_eq!(info.stage, "foundation");
        assert!(!info.description.is_empty());
    }

    #[test]
    fn tauri_can_invoke_get_app_info() {
        let app = mock_builder()
            .invoke_handler(tauri::generate_handler![get_app_info])
            .build(mock_context(noop_assets()))
            .expect("failed to build test app");

        let webview = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("failed to build test webview");

        let response = get_ipc_response(
            &webview,
            InvokeRequest {
                cmd: "get_app_info".into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: "tauri://localhost".parse().expect("webview url"),
                body: InvokeBody::default(),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .expect("invoke get_app_info");

        let info: AppInfo = response.deserialize().expect("deserialize app info");
        assert_eq!(info.name, "Vsmart Sync");
        assert_eq!(info.stage, "foundation");
    }

    #[test]
    fn database_status_ipc_omits_secrets() {
        use crate::database::{DatabaseRuntime, DatabaseStatus};

        let app = mock_builder()
            .manage(DatabaseRuntime::initialize())
            .invoke_handler(tauri::generate_handler![super::get_database_status])
            .build(mock_context(noop_assets()))
            .expect("failed to build test app");

        let webview = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("failed to build test webview");

        let response = get_ipc_response(
            &webview,
            InvokeRequest {
                cmd: "get_database_status".into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: "tauri://localhost".parse().expect("webview url"),
                body: InvokeBody::default(),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .expect("invoke get_database_status");

        let status: DatabaseStatus = response.deserialize().expect("deserialize status");
        let json = serde_json::to_string(&status).expect("json");
        assert!(!json.contains("password"));
        assert!(!json.contains("postgres://"));
        assert!(!status.user.is_empty());
        assert!(status.port > 0);
    }
}
