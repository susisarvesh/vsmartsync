#![allow(clippy::too_many_arguments)]
//! Start enrollment on a COSEC device after a documented capability check.
//!
//! Order: refuse a competing `set_user` job, acquire the provision lease, then
//! create the user on the device when no provisioned mapping already accounts
//! for that write, `enrolluser`, confirm the count increased, and store the
//! user–credential–device link only while that lease generation still matches.
//! The lease covers `users?action=set`, `enrolluser?action=enroll`, reader
//! configuration, and `enable-fr`. Before each of those writes after the
//! first, the same provision generation is renewed. Renewal cannot cancel a
//! request the device has already accepted. The capability read before this
//! sequence is three `action=get` documents and does not change device state.
//! The face template is not downloaded. A JPEG or PNG display picture may be
//! saved on the person after a face enrollment. Card numbers are encrypted at rest.
//!
//! Guide v28 response code 16 means the reader is in another menu and will not
//! accept a command. While that screen is up, this module does not send another
//! request, so a card or face can be stored on the user.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{Duration, Utc};
use tokio::sync::Barrier;
use uuid::Uuid;

/// Guide v28: enrollment was refused because the reader is in another menu.
const DEVICE_BUSY: i32 = 16;
/// Seconds with no device requests so the reader can accept a card or face.
const CAPTURE_QUIET_SECS: u64 = 12;
/// A card reader leaves enrollment if another request arrives before the tap.
/// This pause is the time the person has to hold the card on the reader.
const CARD_PRESENT_QUIET_SECS: u64 = 60;
/// Held across one capture sequence. An enroll request can take 90 seconds and
/// a card pause is 60 seconds, so a two-step capture can outlive five minutes.
/// Expiry does not cancel an in-flight request. A newer generation can acquire,
/// and this capture must not commit success or release that generation.
const CAPTURE_LEASE: Duration = Duration::minutes(5);

/// Pauses around the capture lease. Production passes `None`.
#[derive(Clone)]
pub(super) struct CaptureLeaseGate {
    acquired_arrived: Arc<Barrier>,
    acquired_release: Arc<Barrier>,
    before_provision_arrived: Arc<Barrier>,
    before_provision_release: Arc<Barrier>,
    after_first_write_arrived: Arc<Barrier>,
    after_first_write_release: Arc<Barrier>,
    before_release_arrived: Arc<Barrier>,
    before_release_release: Arc<Barrier>,
    fail_acquire: Arc<AtomicBool>,
    fail_validation: Arc<AtomicBool>,
    fail_renew: Arc<AtomicBool>,
}

impl CaptureLeaseGate {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new() -> Self {
        Self {
            acquired_arrived: Arc::new(Barrier::new(2)),
            acquired_release: Arc::new(Barrier::new(2)),
            before_provision_arrived: Arc::new(Barrier::new(2)),
            before_provision_release: Arc::new(Barrier::new(2)),
            after_first_write_arrived: Arc::new(Barrier::new(2)),
            after_first_write_release: Arc::new(Barrier::new(2)),
            before_release_arrived: Arc::new(Barrier::new(2)),
            before_release_release: Arc::new(Barrier::new(2)),
            fail_acquire: Arc::new(AtomicBool::new(false)),
            fail_validation: Arc::new(AtomicBool::new(false)),
            fail_renew: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn fail_renew(&self) {
        self.fail_renew.store(true, Ordering::Relaxed);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn fail_acquire(&self) {
        self.fail_acquire.store(true, Ordering::Relaxed);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn fail_validation(&self) {
        self.fail_validation.store(true, Ordering::Relaxed);
    }

    fn acquire_fails(&self) -> bool {
        self.fail_acquire.load(Ordering::Relaxed)
    }

    fn validation_fails(&self) -> bool {
        self.fail_validation.load(Ordering::Relaxed)
    }

    fn renew_fails(&self) -> bool {
        self.fail_renew.load(Ordering::Relaxed)
    }

    pub(super) async fn arrive_acquired(&self) {
        self.acquired_arrived.wait().await;
    }

    pub(super) async fn release_acquired(&self) {
        self.acquired_release.wait().await;
    }

    pub(super) async fn arrive_before_provision(&self) {
        self.before_provision_arrived.wait().await;
    }

    pub(super) async fn release_before_provision(&self) {
        self.before_provision_release.wait().await;
    }

    pub(super) async fn arrive_after_first_write(&self) {
        self.after_first_write_arrived.wait().await;
    }

    pub(super) async fn release_after_first_write(&self) {
        self.after_first_write_release.wait().await;
    }

    pub(super) async fn arrive_before_release(&self) {
        self.before_release_arrived.wait().await;
    }

    pub(super) async fn release_before_release(&self) {
        self.before_release_release.wait().await;
    }
}

use crate::common::{DevicePasswordVault, SecretError, SecretVault};
use crate::database::models::{EnrollmentSessionWriteRecord, EnrollmentWriteRecord};
use crate::database::repositories::{
    CredentialRepository, DeviceRepository, DeviceUserRepository, EnrollmentRepository,
    EnrollmentSessionRepository, FinishCapture, MatrixOperation, MatrixOperationLeaseError,
    SyncJobError, SyncJobRepository, UserDeviceRepository, UserRepository, SET_USER,
    STATUS_CLAIMED, STATUS_FAILED, STATUS_PENDING, STATUS_RETRY, STATUS_SUCCEEDED,
};
use crate::database::{DatabaseError, DbPool};
use crate::domains::credentials::{
    self, card_identifier_digest, hardware_credential_write, normalize_card_identifier,
    CredentialType, HardwareCredentialDraft,
};
use crate::domains::device_users::{self, DeviceUserError};
use crate::domains::devices::DeviceStatus;
use crate::domains::synchronization::matrix_display_name;
use crate::domains::users::{self, UserStatus};
use crate::matrix::{
    capture_enroll_type, capture_increased, capture_steps, combined_capture_complete,
    configured_reader, diagnose_card_read, door_access_mode, parse_card_key_flags,
    parse_internal_card_format, parse_smart_card_format, pending_capture_steps, reader_slots,
    CaptureFactor, CaptureStep, CardReadAttempt, CardReaderFamily, HardwareEnrollType,
    MatrixAdapter, MatrixAdapterError, ParsedCardCredential, ReportedReaderSlot, SetUserParams,
};

use super::gate::DeviceEnrollmentGuard;
use super::session::{
    should_persist, terminal_after_capture, to_view, CaptureVerdict, CardRead, EnrollmentSession,
    EnrollmentSessionStatus, PersistVerdict,
};
use super::{
    get_enrollment, DeviceEnrollmentOptions, Enrollment, EnrollmentError, EnrollmentOption,
    EnrollmentStatus,
};

pub struct PreparedEnrollment {
    pub session: EnrollmentSession,
    pub guard: DeviceEnrollmentGuard,
}

pub async fn device_enrollment_options(
    devices: &DeviceRepository,
    vault: &DevicePasswordVault,
    matrix: &MatrixAdapter,
    device_id: Uuid,
) -> Result<DeviceEnrollmentOptions, EnrollmentError> {
    let device = load_active_device(devices, device_id).await?;
    let password = decrypt_password(vault, &device.password_ciphertext)?;
    let port = device_port(device.port)?;
    let reported = matrix
        .enrollment_capabilities(&device.host, port, &device.username, &password)
        .await
        .map_err(map_matrix_error)?;
    drop(password);
    record_online(devices, device_id).await;

    let mut assignable_credential_types = Vec::new();
    for enroll_type in &reported.types {
        for credential_type in enroll_type.assignable_credential_types() {
            if !assignable_credential_types
                .iter()
                .any(|existing: &String| existing == credential_type)
            {
                assignable_credential_types.push((*credential_type).to_string());
            }
        }
    }
    Ok(DeviceEnrollmentOptions {
        device_id,
        reader_label: reported.reader_label,
        assignable_credential_types,
        options: reported
            .types
            .into_iter()
            .map(|enroll_type| EnrollmentOption {
                enroll_type: enroll_type.as_str().to_string(),
                label: enroll_type.label().to_string(),
            })
            .collect(),
    })
}

pub async fn card_reader_status(
    devices: &DeviceRepository,
    vault: &DevicePasswordVault,
    matrix: &MatrixAdapter,
    device_id: Uuid,
) -> Result<super::CardReaderStatus, EnrollmentError> {
    let device = load_active_device(devices, device_id).await?;
    let password = decrypt_password(vault, &device.password_ciphertext)?;
    let port = device_port(device.port)?;
    let docs = matrix
        .card_config_documents(&device.host, port, &device.username, &password)
        .await
        .map_err(map_matrix_error)?;
    drop(password);
    record_online(devices, device_id).await;
    let reader = configured_reader(&docs.reader);
    let readers = reader_slots(&docs.reader)
        .into_iter()
        .map(|slot: ReportedReaderSlot| super::ReaderSlotStatus {
            slot: slot.slot.to_string(),
            code: slot.code,
            label: slot.label.to_string(),
            family: slot.family.map(|family| family.as_str().to_string()),
        })
        .collect();
    let access_mode = door_access_mode(&docs.reader);
    let flags = parse_card_key_flags(&docs.basic);
    let format = docs
        .smart_card_format
        .as_deref()
        .map(parse_smart_card_format)
        .unwrap_or_default();
    let internal = docs
        .internal_card_format
        .as_deref()
        .map(parse_internal_card_format)
        .unwrap_or_default();
    if let Some(reader) = reader {
        tracing::info!(
            device_id = %device_id,
            reader = reader.label,
            reader_code = reader.code,
            "reader_config_loaded"
        );
    }
    if docs.smart_card_format.is_some() {
        tracing::info!(
            device_id = %device_id,
            reader1 = reader.map(|value| value.code),
            card_type = format.card_type.map(|value| value.as_str()),
            card_number_mode = format.identifier.map(|value| value.as_str()),
            read_csn = format.read_csn.as_deref(),
            max_no_of_bits = internal.max_no_of_bits,
            "smart_card_config_loaded"
        );
    }
    tracing::info!(
        device_id = %device_id,
        mifare_custom_key_enabled = flags.mifare_custom_key_enabled,
        hid_iclass_custom_key_enabled = flags.hid_iclass_custom_key_enabled,
        card_custom_key_auto_update = flags.card_custom_key_auto_update,
        "card key flags read"
    );
    let family = reader.and_then(|value| value.family);
    let supported = family.is_some();
    let mut message = match reader {
        None => "No card reader is configured on this device.".to_string(),
        Some(value) if value.family == Some(CardReaderFamily::Mifare) => {
            "Present your MIFARE card on the reader.".to_string()
        }
        Some(value) if value.family.is_some_and(|family| !family.uses_card_read()) => format!(
            "This device reports {} (reader code {}). The smart-card read does not detect a card on that setting. Click Enroll on device, then hold the card on the reader.",
            value.label, value.code
        ),
        Some(_) if supported => "Ready to test card.".to_string(),
        Some(_) => "This reader is configured, but card compatibility is not documented for it."
            .to_string(),
    };
    if flags.mifare_custom_key_enabled || flags.hid_iclass_custom_key_enabled {
        message.push_str(" A custom card key is enabled. Reading may depend on that key.");
    }
    Ok(super::CardReaderStatus {
        device_id,
        reader: reader.and_then(|value| value.family.map(|family| family.as_str().to_string())),
        reader_label: reader.map(|value| value.label.to_string()),
        reader_code: reader.map(|value| value.code),
        readers,
        door_access_mode: access_mode,
        supported,
        card_type: format.card_type.map(|value| value.as_str().to_string()),
        card_type_label: format.card_type.map(|value| value.label().to_string()),
        identifier: format.identifier.map(|value| value.as_str().to_string()),
        identifier_label: format.identifier.map(|value| value.label().to_string()),
        mifare_custom_key_enabled: flags.mifare_custom_key_enabled,
        hid_iclass_custom_key_enabled: flags.hid_iclass_custom_key_enabled,
        card_custom_key_auto_update: flags.card_custom_key_auto_update,
        read_csn: format.read_csn,
        max_card_bits: internal.max_no_of_bits,
        message,
    })
}

pub async fn test_card(
    devices: &DeviceRepository,
    vault: &DevicePasswordVault,
    matrix: &MatrixAdapter,
    device_id: Uuid,
) -> Result<super::CardTestResult, EnrollmentError> {
    let device = load_active_device(devices, device_id).await?;
    let password = decrypt_password(vault, &device.password_ciphertext)?;
    let port = device_port(device.port)?;
    let docs = matrix
        .card_config_documents(&device.host, port, &device.username, &password)
        .await
        .map_err(map_matrix_error)?;
    let reader = configured_reader(&docs.reader);
    let format = docs
        .smart_card_format
        .as_deref()
        .map(parse_smart_card_format)
        .unwrap_or_default();
    let internal = docs
        .internal_card_format
        .as_deref()
        .map(parse_internal_card_format)
        .unwrap_or_default();
    tracing::info!(
        device_id = %device_id,
        reader = reader.map(|value| value.label),
        reader1 = reader.map(|value| value.code),
        card_type = format.card_type.map(|value| value.as_str()),
        card_number_mode = format.identifier.map(|value| value.as_str()),
        read_csn = format.read_csn.as_deref(),
        max_no_of_bits = internal.max_no_of_bits,
        "card_test_started"
    );
    let family = reader.and_then(|value| value.family);
    let attempt = if family.is_none() {
        CardReadAttempt::NotAttempted
    } else if family.is_some_and(|family| !family.uses_card_read()) {
        tracing::info!(
            device_id = %device_id,
            reader1 = reader.map(|value| value.code),
            "reader does not use the smart-card read"
        );
        CardReadAttempt::DirectEnrollment
    } else {
        match matrix
            .read_card(&device.host, port, &device.username, &password)
            .await
        {
            Ok(parsed) => CardReadAttempt::Read(parsed),
            Err(error) => attempt_from_adapter(error),
        }
    };
    drop(password);
    record_online(devices, device_id).await;
    let report = diagnose_card_read(&docs.reader, attempt);
    match report.outcome {
        "success" => tracing::info!(
            device_id = %device_id,
            response_code = report.response_code,
            card_type = report.card_type.as_deref(),
            card_number = report.card_number.as_deref().map(mask_card_number),
            "card_detected"
        ),
        "timeout" => tracing::info!(
            device_id = %device_id,
            response_code = report.response_code,
            "card_test_timeout"
        ),
        "wrong_card_type" | "incompatible" => {
            tracing::info!(
                device_id = %device_id,
                outcome = report.outcome,
                response_code = report.response_code,
                "card_wrong_type"
            )
        }
        "key_mismatch" => tracing::info!(
            device_id = %device_id,
            response_code = report.response_code,
            "card_key_mismatch"
        ),
        "read_failed" | "parameters_not_applicable" => {
            tracing::info!(
                device_id = %device_id,
                outcome = report.outcome,
                response_code = report.response_code,
                "card_read_failed"
            )
        }
        _ => tracing::info!(
            device_id = %device_id,
            outcome = report.outcome,
            response_code = report.response_code,
            "card_read_failed"
        ),
    }
    Ok(super::CardTestResult {
        device_id,
        outcome: report.outcome.to_string(),
        message: report.message,
        compatible: report.compatible,
        reader: report.reader,
        reader_label: report.reader_label,
        card_type: report.card_type,
        card_type_label: report.card_type_label,
        card_number: report.card_number.as_deref().map(mask_card_number),
        response_code: report.response_code,
    })
}

fn attempt_from_adapter(error: MatrixAdapterError) -> CardReadAttempt {
    match error {
        MatrixAdapterError::Timeout => CardReadAttempt::TimedOut,
        MatrixAdapterError::Unreachable => CardReadAttempt::Unreachable,
        MatrixAdapterError::AuthFailed => CardReadAttempt::AuthFailed,
        MatrixAdapterError::ApiError { code } => CardReadAttempt::DeviceCode(code),
        _ => CardReadAttempt::BadResponse,
    }
}

fn mask_card_number(number: &str) -> String {
    let chars: Vec<char> = number.chars().collect();
    if chars.len() < 8 {
        return "****".to_string();
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars.iter().skip(chars.len() - 4).collect();
    format!("{head}****{tail}")
}

pub async fn read_card(
    devices: &DeviceRepository,
    vault: &DevicePasswordVault,
    matrix: &MatrixAdapter,
    device_id: Uuid,
) -> Result<CardRead, EnrollmentError> {
    let device = load_active_device(devices, device_id).await?;
    let password = decrypt_password(vault, &device.password_ciphertext)?;
    let port = device_port(device.port)?;
    let parsed = matrix
        .read_card(&device.host, port, &device.username, &password)
        .await
        .map_err(map_matrix_error)?;
    drop(password);
    record_online(devices, device_id).await;
    Ok(CardRead {
        device_id,
        card_type: parsed.card_type.map(|value| value.as_str().to_string()),
        card_type_label: parsed.card_type.map(|value| value.label().to_string()),
        card_number: parsed.card_number,
    })
}

/// Validate, lock the device, and insert a `starting` session.
///
/// The guard must be held until `execute_device_enrollment` finishes. There is
/// no documented Matrix cancel, so dropping the guard only releases our lock.
pub async fn prepare_device_enrollment(
    sessions: &EnrollmentSessionRepository,
    users: &UserRepository,
    devices: &DeviceRepository,
    assignments: &UserDeviceRepository,
    vault: &DevicePasswordVault,
    matrix: &MatrixAdapter,
    gate: &super::DeviceEnrollmentGate,
    device_id: Uuid,
    user_id: Uuid,
    enroll_type: &str,
) -> Result<PreparedEnrollment, EnrollmentError> {
    let enroll_type = HardwareEnrollType::parse(enroll_type).ok_or(EnrollmentError::InvalidType)?;
    let user = users
        .find_by_id(user_id)
        .await
        .map_err(map_db_error)?
        .ok_or(EnrollmentError::UserNotFound)?;
    if user.status != UserStatus::Active.as_str() {
        return Err(EnrollmentError::UserInactive);
    }
    let assigned = assignments
        .contains_pair(user_id, device_id)
        .await
        .map_err(map_db_error)?;
    if !assigned {
        return Err(EnrollmentError::UserNotAssigned);
    }

    let device = load_active_device(devices, device_id).await?;
    let password = decrypt_password(vault, &device.password_ciphertext)?;
    let port = device_port(device.port)?;
    // Read-only: device-basic-config, reader-config, and enroll-options, each
    // with action=get. This does not take the operation lease and does not
    // change door mode, users, or credentials. Deletion can still proceed.
    let supported = retry_if_reader_busy(|| {
        matrix.enrollment_capabilities(&device.host, port, &device.username, &password)
    })
    .await?;
    if !supported.types.contains(&enroll_type) {
        record_online(devices, device_id).await;
        return Err(EnrollmentError::Unsupported);
    }
    drop(password);

    let session_id = Uuid::new_v4();
    let guard = DeviceEnrollmentGuard::acquire(gate, device_id, session_id)?;
    let now = Utc::now();
    let record = EnrollmentSessionWriteRecord {
        id: session_id,
        user_id,
        device_id,
        enroll_type: enroll_type.as_str().to_string(),
        status: EnrollmentSessionStatus::Starting.as_str().to_string(),
        started_at: now,
        created_at: now,
        updated_at: now,
    };
    if let Err(error) = sessions.insert(&record).await {
        return Err(map_db_error(error));
    }
    let stored = sessions
        .find_by_id(session_id)
        .await
        .map_err(map_db_error)?
        .ok_or(EnrollmentError::Unavailable)?;
    tracing::info!(
        enrollment_id = %session_id,
        user_id = %user_id,
        device_id = %device_id,
        credential_type = enroll_type.as_str(),
        "enrollment_started"
    );
    Ok(PreparedEnrollment {
        session: to_view(&stored),
        guard,
    })
}

pub async fn enroll_on_device(
    sessions: &EnrollmentSessionRepository,
    enrollments: &EnrollmentRepository,
    users: &UserRepository,
    _credentials: &CredentialRepository,
    devices: &DeviceRepository,
    assignments: &UserDeviceRepository,
    _device_users_repo: &DeviceUserRepository,
    vault: &DevicePasswordVault,
    matrix: &MatrixAdapter,
    gate: &super::DeviceEnrollmentGate,
    pool: DbPool,
    device_id: Uuid,
    user_id: Uuid,
    enroll_type: &str,
) -> Result<Enrollment, EnrollmentError> {
    let prepared = prepare_device_enrollment(
        sessions,
        users,
        devices,
        assignments,
        vault,
        matrix,
        gate,
        device_id,
        user_id,
        enroll_type,
    )
    .await?;
    let enrollment_id =
        execute_device_enrollment(pool, prepared.guard, prepared.session.id, matrix.clone())
            .await?;
    get_enrollment(enrollments, enrollment_id).await
}

/// Run the physical enrollment. The guard releases the device lock on drop.
pub async fn execute_device_enrollment(
    pool: DbPool,
    guard: DeviceEnrollmentGuard,
    session_id: Uuid,
    matrix: MatrixAdapter,
) -> Result<Uuid, EnrollmentError> {
    let _guard = guard;
    let sessions = EnrollmentSessionRepository::new(pool.clone());
    let users = UserRepository::new(pool.clone());
    let devices = DeviceRepository::new(pool.clone());
    let device_users_repo = DeviceUserRepository::new(pool.clone());
    let jobs = SyncJobRepository::new(pool.clone());

    let session = sessions
        .find_by_id(session_id)
        .await
        .map_err(map_db_error)?
        .ok_or(EnrollmentError::SessionNotFound)?;
    let enroll_type =
        HardwareEnrollType::parse(&session.enroll_type).ok_or(EnrollmentError::InvalidType)?;
    let user_id = session.user_id;
    let device_id = session.device_id;

    let vault = match SecretVault::open() {
        Ok(vault) => vault,
        Err(error) => {
            close_session(
                &sessions,
                session_id,
                EnrollmentSessionStatus::Failed,
                &map_secret_error(error).to_string(),
                user_id,
                device_id,
                enroll_type.as_str(),
            )
            .await;
            return Err(EnrollmentError::SecretUnavailable);
        }
    };
    let outcome = run_capture(
        &sessions,
        &users,
        &devices,
        &device_users_repo,
        &jobs,
        &vault,
        &matrix,
        session_id,
        user_id,
        device_id,
        enroll_type,
        None,
    )
    .await;

    match outcome {
        Ok(saved) => {
            let generation = saved.lease_generation;
            let result = persist_capture(
                &sessions,
                &users,
                &vault,
                session_id,
                user_id,
                device_id,
                enroll_type,
                generation,
                saved,
            )
            .await;
            if !matches!(result, Err(EnrollmentError::MatrixOperationStale)) {
                release_capture_lease(&users, user_id, generation, None).await;
            }
            result
        }
        Err(EnrollmentError::Cancelled) => Err(EnrollmentError::Cancelled),
        Err(error) => {
            let capture = match error {
                EnrollmentError::Timeout => CaptureVerdict::TimedOut,
                EnrollmentError::NotCaptured => CaptureVerdict::Unchanged,
                _ => CaptureVerdict::Failed,
            };
            let status = terminal_after_capture(false, capture, None);
            close_session(
                &sessions,
                session_id,
                status,
                &error.to_string(),
                user_id,
                device_id,
                enroll_type.as_str(),
            )
            .await;
            Err(error)
        }
    }
}

pub(super) struct SavedCapture {
    card_number: Option<String>,
    card_type: Option<String>,
    identifier_type: Option<String>,
    identifier_unavailable: bool,
    /// Card command for a two-step enrollment. The face row is stored with it.
    paired_card: Option<HardwareEnrollType>,
    /// Provision generation acquired for this capture. Still held when this returns.
    lease_generation: i64,
}

pub(super) async fn run_capture(
    sessions: &EnrollmentSessionRepository,
    users: &UserRepository,
    devices: &DeviceRepository,
    device_users_repo: &DeviceUserRepository,
    jobs: &SyncJobRepository,
    vault: &SecretVault,
    matrix: &MatrixAdapter,
    session_id: Uuid,
    user_id: Uuid,
    device_id: Uuid,
    enroll_type: HardwareEnrollType,
    gate: Option<CaptureLeaseGate>,
) -> Result<SavedCapture, EnrollmentError> {
    let user = users
        .find_by_id(user_id)
        .await
        .map_err(map_db_error)?
        .ok_or(EnrollmentError::UserNotFound)?;
    let device = load_active_device(devices, device_id).await?;
    let password = decrypt_password(vault, &device.password_ciphertext)?;
    let port = device_port(device.port)?;

    let mapping =
        device_users::ensure_mapping(device_users_repo, users, devices, user_id, device_id)
            .await
            .map_err(map_device_user_error)?;
    let ref_user_id = u32::try_from(mapping.matrix_ref_user_id).unwrap_or(u32::MAX);
    if ref_user_id > 99_999_999 {
        return Err(EnrollmentError::InvalidArgument);
    }
    let job_statuses = jobs
        .statuses_for(device_id, user_id, SET_USER)
        .await
        .map_err(map_job_error)?;
    if matches!(
        initial_set_user(mapping.provisioned_at.is_some(), &job_statuses),
        InitialSet::Block
    ) {
        return Err(EnrollmentError::SyncJob);
    }
    let generation = acquire_capture_lease(users, user_id, gate.as_ref()).await?;
    let keep_lease = Arc::new(AtomicBool::new(false));
    let outcome = capture_after_lease(
        sessions,
        users,
        devices,
        device_users_repo,
        matrix,
        session_id,
        user_id,
        device_id,
        enroll_type,
        &device,
        port,
        &password,
        &mapping,
        ref_user_id,
        &user.username,
        generation,
        gate.clone(),
        Arc::clone(&keep_lease),
    )
    .await;
    match outcome {
        Ok(mut saved) => {
            saved.lease_generation = generation;
            Ok(saved)
        }
        Err(error) => {
            if !keep_lease.load(Ordering::Relaxed) {
                release_capture_lease(users, user_id, generation, gate.as_ref()).await;
            }
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn capture_after_lease(
    sessions: &EnrollmentSessionRepository,
    users: &UserRepository,
    devices: &DeviceRepository,
    device_users_repo: &DeviceUserRepository,
    matrix: &MatrixAdapter,
    session_id: Uuid,
    user_id: Uuid,
    device_id: Uuid,
    enroll_type: HardwareEnrollType,
    device: &crate::database::models::DeviceRecord,
    port: u16,
    password: &str,
    mapping: &crate::domains::device_users::DeviceUser,
    ref_user_id: u32,
    username: &str,
    generation: i64,
    gate: Option<CaptureLeaseGate>,
    keep_lease: Arc<AtomicBool>,
) -> Result<SavedCapture, EnrollmentError> {
    pause_capture(gate.as_ref(), CapturePause::Acquired).await;
    if mapping.provisioned_at.is_none() {
        let params = SetUserParams {
            user_id: mapping.matrix_user_id.clone(),
            ref_user_id,
            name: matrix_display_name(username),
            user_active: Some(true),
            enable_fr: match enroll_type {
                HardwareEnrollType::Face
                | HardwareEnrollType::CardThenFace
                | HardwareEnrollType::FaceThenCard => Some(true),
                _ => None,
            },
        };
        match matrix
            .set_user(&device.host, port, &device.username, password, &params)
            .await
        {
            Ok(()) => {}
            Err(error) if reader_is_busy(&error) => {
                quiet_for_reader().await;
                continue_capture_lease(users, user_id, generation, gate.as_ref(), &keep_lease)
                    .await?;
                matrix
                    .set_user(&device.host, port, &device.username, password, &params)
                    .await
                    .map_err(map_matrix_error)?;
            }
            Err(error) => return Err(map_matrix_error(error)),
        }
        pause_capture(gate.as_ref(), CapturePause::BeforeProvision).await;
        if let Err(error) = record_provision(
            device_users_repo,
            user_id,
            mapping.id,
            generation,
            gate.as_ref(),
        )
        .await
        {
            if matches!(
                error,
                EnrollmentError::MatrixOperationStale | EnrollmentError::Unavailable
            ) {
                keep_lease.store(true, Ordering::Relaxed);
            }
            return Err(error);
        }
        pause_capture(gate.as_ref(), CapturePause::AfterFirstWrite).await;
    }

    continue_capture_lease(users, user_id, generation, gate.as_ref(), &keep_lease).await?;
    let reader_config = if stores_card(enroll_type) {
        continue_capture_lease(users, user_id, generation, gate.as_ref(), &keep_lease).await?;
        match matrix
            .enable_card_and_face_access(&device.host, port, &device.username, &password)
            .await
        {
            Ok(config) => config,
            Err(error) if reader_is_busy(&error) => {
                quiet_for_reader().await;
                continue_capture_lease(users, user_id, generation, gate.as_ref(), &keep_lease)
                    .await?;
                matrix
                    .enable_card_and_face_access(&device.host, port, &device.username, &password)
                    .await
                    .map_err(map_matrix_error)?
            }
            Err(error) => return Err(map_matrix_error(error)),
        }
    } else {
        String::new()
    };
    if enroll_type.is_two_step() {
        return capture_two_factors(
            sessions,
            users,
            devices,
            matrix,
            session_id,
            user_id,
            device_id,
            enroll_type,
            &device.host,
            port,
            &device.username,
            &password,
            &mapping.matrix_user_id,
            &reader_config,
            generation,
            gate.clone(),
            Arc::clone(&keep_lease),
        )
        .await;
    }

    let capture_type = capture_enroll_type(enroll_type, &reader_config);
    if capture_type != enroll_type {
        tracing::info!(
            enrollment_id = %session_id,
            device_id = %device_id,
            requested = enroll_type.as_str(),
            capture = capture_type.as_str(),
            matrix_type = capture_type.matrix_type(),
            "card enrollment uses the read-only card command"
        );
    }

    let before = matrix
        .credential_counts(
            &device.host,
            port,
            &device.username,
            &password,
            &mapping.matrix_user_id,
        )
        .await
        .map_err(map_matrix_error)?;
    let before_cards = if stores_card(enroll_type) {
        matrix
            .get_card_credential(
                &device.host,
                port,
                &device.username,
                &password,
                &mapping.matrix_user_id,
            )
            .await
            .map(|card| card.card_numbers)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if reader_in_menu(
        matrix,
        &device.host,
        port,
        &device.username,
        &password,
        &mapping.matrix_user_id,
    )
    .await
    {
        quiet_for_reader().await;
    }
    if !advance(
        sessions,
        session_id,
        EnrollmentSessionStatus::WaitingForCard,
    )
    .await?
    {
        return Err(EnrollmentError::Cancelled);
    }
    tracing::info!(
        enrollment_id = %session_id,
        user_id = %user_id,
        device_id = %device_id,
        credential_type = capture_type.as_str(),
        matrix_type = capture_type.matrix_type(),
        "enrollment_waiting"
    );

    capture_on_reader(
        matrix,
        users,
        &device.host,
        port,
        &device.username,
        &password,
        &mapping.matrix_user_id,
        capture_type,
        device_id,
        user_id,
        before,
        &before_cards,
        generation,
        gate.as_ref(),
        &keep_lease,
    )
    .await?;

    if !advance(sessions, session_id, EnrollmentSessionStatus::Verifying).await? {
        return Err(EnrollmentError::Cancelled);
    }

    let mut parsed = ParsedCardCredential::default();
    let mut identifier_unavailable = false;
    if stores_card(capture_type) {
        match matrix
            .get_card_credential(
                &device.host,
                port,
                &device.username,
                &password,
                &mapping.matrix_user_id,
            )
            .await
        {
            Ok(card) => {
                identifier_unavailable = card.card_number.is_none();
                parsed = card;
            }
            Err(error) => {
                tracing::warn!(
                    enrollment_id = %session_id,
                    device_id = %device_id,
                    error = %map_matrix_error(error),
                    "card identifier was not returned after enrollment"
                );
                identifier_unavailable = true;
            }
        }
    }

    if enroll_type == HardwareEnrollType::Face {
        continue_capture_lease(users, user_id, generation, gate.as_ref(), &keep_lease).await?;
        if let Err(error) = matrix
            .set_face_recognition_enabled(
                &device.host,
                port,
                &device.username,
                &password,
                &mapping.matrix_user_id,
                true,
            )
            .await
        {
            if !matches!(error, MatrixAdapterError::BadResponse) {
                return Err(map_matrix_error(error));
            }
            tracing::warn!(
                device_id = %device_id,
                user_id = %user_id,
                "face recognition flag was not confirmed; enrollment is still stored for the user"
            );
        }
    }
    if stores_face(enroll_type) {
        remember_face_photo(
            users,
            matrix,
            user_id,
            device_id,
            &device.host,
            port,
            &device.username,
            &password,
            &mapping.matrix_user_id,
        )
        .await;
    }
    record_online(devices, device_id).await;

    let card_number = parsed
        .card_number
        .as_deref()
        .and_then(|value| normalize_card_identifier(value).ok());
    if stores_card(capture_type) && card_number.is_none() {
        identifier_unavailable = true;
    }
    Ok(SavedCapture {
        card_number,
        card_type: parsed.card_type.map(|value| value.as_str().to_string()),
        identifier_type: parsed
            .identifier_type
            .map(|value| value.as_str().to_string()),
        identifier_unavailable,
        paired_card: None,
        lease_generation: 0,
    })
}

async fn capture_two_factors(
    sessions: &EnrollmentSessionRepository,
    users: &UserRepository,
    devices: &DeviceRepository,
    matrix: &MatrixAdapter,
    session_id: Uuid,
    user_id: Uuid,
    device_id: Uuid,
    enroll_type: HardwareEnrollType,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    matrix_user_id: &str,
    reader_config: &str,
    generation: i64,
    gate: Option<CaptureLeaseGate>,
    keep_lease: Arc<AtomicBool>,
) -> Result<SavedCapture, EnrollmentError> {
    let before = matrix
        .credential_counts(host, port, username, password, matrix_user_id)
        .await
        .map_err(map_matrix_error)?;
    let before_cards = matrix
        .get_card_credential(host, port, username, password, matrix_user_id)
        .await
        .map(|card| card.card_numbers)
        .unwrap_or_default();
    if reader_in_menu(matrix, host, port, username, password, matrix_user_id).await {
        quiet_for_reader().await;
    }
    let card_step = capture_steps(enroll_type, reader_config)
        .and_then(|steps: Vec<CaptureStep>| {
            steps
                .into_iter()
                .find(|step| step.factor == CaptureFactor::Card)
                .map(|step| step.enroll_type)
        })
        .ok_or(EnrollmentError::InvalidType)?;
    for step in pending_capture_steps(enroll_type, reader_config, before) {
        let waiting = sessions
            .mark_waiting_factor(session_id, step.factor.as_str(), Utc::now())
            .await
            .map_err(map_db_error)?;
        if !waiting {
            return Err(EnrollmentError::Cancelled);
        }
        tracing::info!(
            enrollment_id = %session_id,
            user_id = %user_id,
            device_id = %device_id,
            credential_type = enroll_type.as_str(),
            step = step.index,
            factor = step.factor.as_str(),
            matrix_type = step.enroll_type.matrix_type(),
            "enrollment_waiting"
        );
        capture_on_reader(
            matrix,
            users,
            host,
            port,
            username,
            password,
            matrix_user_id,
            step.enroll_type,
            device_id,
            user_id,
            before,
            &before_cards,
            generation,
            gate.as_ref(),
            &keep_lease,
        )
        .await?;
    }

    if !advance(sessions, session_id, EnrollmentSessionStatus::Verifying).await? {
        return Err(EnrollmentError::Cancelled);
    }
    let mut after = matrix
        .credential_counts(host, port, username, password, matrix_user_id)
        .await
        .map_err(map_matrix_error)?;
    let mut parsed = ParsedCardCredential::default();
    let mut identifier_unavailable;
    match matrix
        .get_card_credential(host, port, username, password, matrix_user_id)
        .await
    {
        Ok(card) => {
            let stored_new_card = card
                .card_numbers
                .iter()
                .any(|number| !before_cards.iter().any(|existing| existing == number));
            if stored_new_card && after.cards <= before.cards {
                after.cards = before.cards.saturating_add(1);
            }
            identifier_unavailable = card.card_number.is_none();
            parsed = card;
        }
        Err(error) => {
            tracing::warn!(
                enrollment_id = %session_id,
                device_id = %device_id,
                error = %map_matrix_error(error),
                "card identifier was not returned after enrollment"
            );
            identifier_unavailable = true;
        }
    }
    if !combined_capture_complete(before, after) {
        return Err(EnrollmentError::NotCaptured);
    }
    continue_capture_lease(users, user_id, generation, gate.as_ref(), &keep_lease).await?;
    if let Err(error) = matrix
        .set_face_recognition_enabled(host, port, username, password, matrix_user_id, true)
        .await
    {
        if !matches!(error, MatrixAdapterError::BadResponse) {
            return Err(map_matrix_error(error));
        }
        tracing::warn!(
            device_id = %device_id,
            user_id = %user_id,
            "face recognition flag was not confirmed; enrollment is still stored for the user"
        );
    }
    if stores_face(enroll_type) {
        remember_face_photo(
            users,
            matrix,
            user_id,
            device_id,
            host,
            port,
            username,
            password,
            matrix_user_id,
        )
        .await;
    }
    record_online(devices, device_id).await;

    let card_number = parsed
        .card_number
        .as_deref()
        .and_then(|value| normalize_card_identifier(value).ok());
    if card_number.is_none() {
        identifier_unavailable = true;
    }
    Ok(SavedCapture {
        card_number,
        card_type: parsed.card_type.map(|value| value.as_str().to_string()),
        identifier_type: parsed
            .identifier_type
            .map(|value| value.as_str().to_string()),
        identifier_unavailable,
        paired_card: Some(card_step),
        lease_generation: 0,
    })
}

async fn persist_capture(
    sessions: &EnrollmentSessionRepository,
    users: &UserRepository,
    vault: &SecretVault,
    session_id: Uuid,
    user_id: Uuid,
    device_id: Uuid,
    enroll_type: HardwareEnrollType,
    generation: i64,
    saved: SavedCapture,
) -> Result<Uuid, EnrollmentError> {
    let still_open = advance(sessions, session_id, EnrollmentSessionStatus::Saving).await?;
    if !should_persist(!still_open, true) {
        return Err(EnrollmentError::Cancelled);
    }
    if let Some(card_step) = saved.paired_card {
        return persist_paired_capture(
            sessions,
            users,
            vault,
            session_id,
            user_id,
            device_id,
            enroll_type,
            generation,
            card_step,
            saved,
        )
        .await;
    }
    let credential_type = CredentialType::parse(enroll_type.credential_type())
        .map_err(|_| EnrollmentError::InvalidType)?;
    let reveal = saved.card_number.is_some();
    let secret = saved
        .card_number
        .clone()
        .unwrap_or_else(|| format!("enrolled:{session_id}"));
    let digest = saved
        .card_number
        .as_deref()
        .map(|number| card_identifier_digest(saved.identifier_type.as_deref(), number));
    let credential = hardware_credential_write(
        vault,
        user_id,
        HardwareCredentialDraft {
            credential_type,
            secret,
            card_type: saved.card_type.clone(),
            identifier_type: saved.identifier_type.clone(),
            reveal_hint: reveal,
        },
    )
    .map_err(map_credential_error)?;
    let now = Utc::now();
    let enrollment = EnrollmentWriteRecord {
        id: Uuid::new_v4(),
        user_id,
        credential_id: credential.id,
        device_id,
        status: EnrollmentStatus::Active.as_str().to_string(),
        cancelled_at: None,
        revoked_at: None,
        activated_at: Some(now),
        identifier_digest: digest,
        created_at: now,
        updated_at: now,
    };
    match sessions
        .finish_capture_for_provision_lease(
            user_id,
            generation,
            session_id,
            &credential,
            &enrollment,
            saved.card_type.as_deref(),
            saved.identifier_type.as_deref(),
            saved.identifier_unavailable,
            now,
            None,
        )
        .await
    {
        Ok(FinishCapture::Saved(id)) => {
            debug_assert_eq!(
                terminal_after_capture(
                    false,
                    CaptureVerdict::Increased,
                    Some(PersistVerdict::Saved)
                ),
                EnrollmentSessionStatus::Success
            );
            tracing::info!(
                enrollment_id = %session_id,
                assignment_id = %id,
                user_id = %user_id,
                device_id = %device_id,
                credential_type = enroll_type.as_str(),
                "credential_saved"
            );
            tracing::info!(
                enrollment_id = %session_id,
                user_id = %user_id,
                device_id = %device_id,
                credential_type = enroll_type.as_str(),
                result = "success",
                "enrollment_completed"
            );
            Ok(id)
        }
        Ok(FinishCapture::Skipped) => Err(EnrollmentError::Cancelled),
        Err(MatrixOperationLeaseError::Database(error)) if error.is_unique_violation() => {
            let status = terminal_after_capture(
                false,
                CaptureVerdict::Increased,
                Some(PersistVerdict::Duplicate),
            );
            close_session(
                sessions,
                session_id,
                status,
                "ENROLLMENT_DUPLICATE",
                user_id,
                device_id,
                enroll_type.as_str(),
            )
            .await;
            Err(EnrollmentError::Duplicate)
        }
        Err(MatrixOperationLeaseError::Stale | MatrixOperationLeaseError::Inconsistent) => {
            Err(EnrollmentError::MatrixOperationStale)
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                enrollment_id = %session_id,
                user_id = %user_id,
                device_id = %device_id,
                credential_type = enroll_type.as_str(),
                "device enrollment needs reconciliation"
            );
            let status = terminal_after_capture(
                false,
                CaptureVerdict::Increased,
                Some(PersistVerdict::Failed),
            );
            close_session(
                sessions,
                session_id,
                status,
                "ENROLLMENT_PERSISTENCE_FAILED",
                user_id,
                device_id,
                enroll_type.as_str(),
            )
            .await;
            Err(EnrollmentError::PersistenceFailed)
        }
    }
}

async fn load_active_device(
    devices: &DeviceRepository,
    device_id: Uuid,
) -> Result<crate::database::models::DeviceRecord, EnrollmentError> {
    let device = devices
        .find_by_id(device_id)
        .await
        .map_err(map_db_error)?
        .ok_or(EnrollmentError::DeviceNotFound)?;
    if DeviceStatus::parse(&device.status).map_err(|_| EnrollmentError::Unavailable)?
        != DeviceStatus::Active
    {
        return Err(EnrollmentError::DeviceInactive);
    }
    Ok(device)
}

fn device_port(port: i32) -> Result<u16, EnrollmentError> {
    u16::try_from(port).map_err(|_| EnrollmentError::InvalidArgument)
}

fn stores_face(enroll_type: HardwareEnrollType) -> bool {
    matches!(
        enroll_type,
        HardwareEnrollType::Face
            | HardwareEnrollType::CardThenFace
            | HardwareEnrollType::FaceThenCard
    )
}

/// Read the display picture after a face enrollment. A missing picture does not
/// fail the enrollment, and the matching template is never requested.
async fn remember_face_photo(
    users: &UserRepository,
    matrix: &MatrixAdapter,
    user_id: Uuid,
    device_id: Uuid,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    matrix_user_id: &str,
) {
    let image = match matrix
        .get_face_image(host, port, username, password, matrix_user_id)
        .await
    {
        Ok(Some(image)) => image,
        Ok(None) => {
            tracing::info!(
                user_id = %user_id,
                device_id = %device_id,
                "face photo was not returned"
            );
            return;
        }
        Err(error) => {
            tracing::warn!(
                user_id = %user_id,
                device_id = %device_id,
                error = %map_matrix_error(error),
                "face photo was not returned"
            );
            return;
        }
    };
    match users::save_face_photo(users, user_id, &image).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(user_id = %user_id, "face photo was not saved");
        }
        Err(error) => {
            tracing::warn!(user_id = %user_id, error = %error, "face photo was not saved");
        }
    }
}

fn stores_card(enroll_type: HardwareEnrollType) -> bool {
    matches!(
        enroll_type,
        HardwareEnrollType::ReadOnlyCard
            | HardwareEnrollType::SmartCard
            | HardwareEnrollType::BiometricThenCard
            | HardwareEnrollType::CardThenFace
            | HardwareEnrollType::FaceThenCard
    )
}

async fn persist_paired_capture(
    sessions: &EnrollmentSessionRepository,
    _users: &UserRepository,
    vault: &SecretVault,
    session_id: Uuid,
    user_id: Uuid,
    device_id: Uuid,
    enroll_type: HardwareEnrollType,
    generation: i64,
    card_step: HardwareEnrollType,
    saved: SavedCapture,
) -> Result<Uuid, EnrollmentError> {
    let credential_type = CredentialType::parse(card_step.credential_type())
        .map_err(|_| EnrollmentError::InvalidType)?;
    let reveal = saved.card_number.is_some();
    let secret = saved
        .card_number
        .clone()
        .unwrap_or_else(|| format!("enrolled:{session_id}"));
    let digest = saved
        .card_number
        .as_deref()
        .map(|number| card_identifier_digest(saved.identifier_type.as_deref(), number));
    let card = hardware_credential_write(
        vault,
        user_id,
        HardwareCredentialDraft {
            credential_type,
            secret,
            card_type: saved.card_type.clone(),
            identifier_type: saved.identifier_type.clone(),
            reveal_hint: reveal,
        },
    )
    .map_err(map_credential_error)?;
    let face = hardware_credential_write(
        vault,
        user_id,
        HardwareCredentialDraft {
            credential_type: CredentialType::Face,
            secret: format!("enrolled:{session_id}:face"),
            card_type: None,
            identifier_type: None,
            reveal_hint: false,
        },
    )
    .map_err(map_credential_error)?;
    let now = Utc::now();
    let card_enrollment = enrollment_write(user_id, card.id, device_id, digest, now);
    let face_enrollment = enrollment_write(user_id, face.id, device_id, None, now);
    match sessions
        .finish_capture_for_provision_lease(
            user_id,
            generation,
            session_id,
            &card,
            &card_enrollment,
            saved.card_type.as_deref(),
            saved.identifier_type.as_deref(),
            saved.identifier_unavailable,
            now,
            Some((&face, &face_enrollment)),
        )
        .await
    {
        Ok(FinishCapture::Saved(id)) => {
            tracing::info!(
                enrollment_id = %session_id,
                assignment_id = %id,
                user_id = %user_id,
                device_id = %device_id,
                credential_type = enroll_type.as_str(),
                "credential_saved"
            );
            tracing::info!(
                enrollment_id = %session_id,
                user_id = %user_id,
                device_id = %device_id,
                credential_type = enroll_type.as_str(),
                result = "success",
                "enrollment_completed"
            );
            Ok(id)
        }
        Ok(FinishCapture::Skipped) => Err(EnrollmentError::Cancelled),
        Err(MatrixOperationLeaseError::Database(error)) if error.is_unique_violation() => {
            close_session(
                sessions,
                session_id,
                EnrollmentSessionStatus::Failed,
                "ENROLLMENT_DUPLICATE",
                user_id,
                device_id,
                enroll_type.as_str(),
            )
            .await;
            Err(EnrollmentError::Duplicate)
        }
        Err(MatrixOperationLeaseError::Stale | MatrixOperationLeaseError::Inconsistent) => {
            Err(EnrollmentError::MatrixOperationStale)
        }
        Err(error) => {
            close_session(
                sessions,
                session_id,
                EnrollmentSessionStatus::PersistenceFailed,
                "ENROLLMENT_PERSISTENCE_FAILED",
                user_id,
                device_id,
                enroll_type.as_str(),
            )
            .await;
            Err(match error {
                MatrixOperationLeaseError::Database(error) => map_db_error(error),
                _ => EnrollmentError::PersistenceFailed,
            })
        }
    }
}

fn enrollment_write(
    user_id: Uuid,
    credential_id: Uuid,
    device_id: Uuid,
    identifier_digest: Option<Vec<u8>>,
    now: chrono::DateTime<Utc>,
) -> EnrollmentWriteRecord {
    EnrollmentWriteRecord {
        id: Uuid::new_v4(),
        user_id,
        credential_id,
        device_id,
        status: EnrollmentStatus::Active.as_str().to_string(),
        cancelled_at: None,
        revoked_at: None,
        activated_at: Some(now),
        identifier_digest,
        created_at: now,
        updated_at: now,
    }
}

fn reader_is_busy(error: &MatrixAdapterError) -> bool {
    matches!(error, MatrixAdapterError::ApiError { code: DEVICE_BUSY })
}

async fn quiet_for_reader() {
    quiet_for(CAPTURE_QUIET_SECS).await;
}

async fn quiet_for(seconds: u64) {
    tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
}

async fn retry_if_reader_busy<T, F, Fut>(mut op: F) -> Result<T, EnrollmentError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, MatrixAdapterError>>,
{
    match op().await {
        Ok(value) => Ok(value),
        Err(error) if reader_is_busy(&error) => {
            quiet_for_reader().await;
            op().await.map_err(map_matrix_error)
        }
        Err(error) => Err(map_matrix_error(error)),
    }
}

async fn reader_in_menu(
    matrix: &MatrixAdapter,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    matrix_user_id: &str,
) -> bool {
    matches!(
        matrix
            .credential_counts(host, port, username, password, matrix_user_id)
            .await,
        Err(error) if reader_is_busy(&error)
    )
}

async fn capture_on_reader(
    matrix: &MatrixAdapter,
    users: &UserRepository,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    matrix_user_id: &str,
    enroll_type: HardwareEnrollType,
    device_id: Uuid,
    user_id: Uuid,
    before: crate::matrix::CredentialCounts,
    before_cards: &[String],
    generation: i64,
    gate: Option<&CaptureLeaseGate>,
    keep_lease: &AtomicBool,
) -> Result<(), EnrollmentError> {
    tracing::info!(
        device_id = %device_id,
        user_id = %user_id,
        enroll_type = enroll_type.as_str(),
        "starting hardware enrollment"
    );
    continue_capture_lease(users, user_id, generation, gate, keep_lease).await?;
    match matrix
        .enroll_user(host, port, username, password, matrix_user_id, enroll_type)
        .await
    {
        Ok(()) => {
            // enrolluser often returns as soon as the reader opens. Another
            // request before the tap closes that screen, so a card held on
            // the reader is ignored.
            if stores_card(enroll_type) {
                quiet_for(CARD_PRESENT_QUIET_SECS).await;
            } else {
                quiet_for_reader().await;
            }
            confirm_capture(
                matrix,
                host,
                port,
                username,
                password,
                matrix_user_id,
                enroll_type,
                before,
                before_cards,
            )
            .await
        }
        Err(error) if reader_is_busy(&error) => {
            quiet_for_reader().await;
            if confirm_capture(
                matrix,
                host,
                port,
                username,
                password,
                matrix_user_id,
                enroll_type,
                before,
                before_cards,
            )
            .await
            .is_ok()
            {
                return Ok(());
            }
            continue_capture_lease(users, user_id, generation, gate, keep_lease).await?;
            matrix
                .enroll_user(host, port, username, password, matrix_user_id, enroll_type)
                .await
                .map_err(map_matrix_error)?;
            quiet_for_reader().await;
            confirm_capture(
                matrix,
                host,
                port,
                username,
                password,
                matrix_user_id,
                enroll_type,
                before,
                before_cards,
            )
            .await
        }
        Err(error) => Err(map_matrix_error(error)),
    }
}

async fn confirm_capture(
    matrix: &MatrixAdapter,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    matrix_user_id: &str,
    enroll_type: HardwareEnrollType,
    before: crate::matrix::CredentialCounts,
    before_cards: &[String],
) -> Result<(), EnrollmentError> {
    if stores_card(enroll_type) {
        if let Ok(card) = matrix
            .get_card_credential(host, port, username, password, matrix_user_id)
            .await
        {
            let stored = card
                .card_numbers
                .iter()
                .any(|number| !before_cards.iter().any(|existing| existing == number));
            if stored {
                return Ok(());
            }
        }
    }
    let mut last_error = None;
    for attempt in 0..4 {
        if attempt > 0 {
            quiet_for_reader().await;
        }
        match matrix
            .credential_counts(host, port, username, password, matrix_user_id)
            .await
        {
            Ok(after) => {
                if capture_increased(enroll_type, before, after) {
                    return Ok(());
                }
                // A credential that was already on the user is not this capture.
                let _already_present = crate::matrix::credential_present(enroll_type, after);
                last_error = None;
            }
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(error) = last_error {
        if reader_is_busy(&error) {
            return Err(EnrollmentError::NotCaptured);
        }
        return Err(map_matrix_error(error));
    }
    Err(EnrollmentError::NotCaptured)
}

async fn advance(
    sessions: &EnrollmentSessionRepository,
    session_id: Uuid,
    status: EnrollmentSessionStatus,
) -> Result<bool, EnrollmentError> {
    let now = Utc::now();
    sessions
        .update_if_open(
            session_id,
            status.as_str(),
            None,
            None,
            None,
            false,
            None,
            None,
            now,
        )
        .await
        .map_err(map_db_error)
}

async fn close_session(
    sessions: &EnrollmentSessionRepository,
    session_id: Uuid,
    status: EnrollmentSessionStatus,
    error_code: &str,
    user_id: Uuid,
    device_id: Uuid,
    enroll_type: &str,
) {
    let now = Utc::now();
    if let Err(error) = sessions
        .update_if_open(
            session_id,
            status.as_str(),
            Some(error_code),
            None,
            None,
            false,
            None,
            Some(now),
            now,
        )
        .await
    {
        tracing::error!(
            error = %error,
            enrollment_id = %session_id,
            "could not record enrollment session"
        );
    }
    match status {
        EnrollmentSessionStatus::Timeout => tracing::info!(
            enrollment_id = %session_id,
            user_id = %user_id,
            device_id = %device_id,
            credential_type = enroll_type,
            result = error_code,
            "enrollment_timeout"
        ),
        EnrollmentSessionStatus::Cancelled => tracing::info!(
            enrollment_id = %session_id,
            user_id = %user_id,
            device_id = %device_id,
            credential_type = enroll_type,
            result = error_code,
            "enrollment_cancelled"
        ),
        EnrollmentSessionStatus::PersistenceFailed => tracing::info!(
            enrollment_id = %session_id,
            user_id = %user_id,
            device_id = %device_id,
            credential_type = enroll_type,
            result = error_code,
            "enrollment_failed"
        ),
        _ => tracing::info!(
            enrollment_id = %session_id,
            user_id = %user_id,
            device_id = %device_id,
            credential_type = enroll_type,
            result = error_code,
            "enrollment_failed"
        ),
    }
}

fn decrypt_password(
    vault: &DevicePasswordVault,
    ciphertext: &[u8],
) -> Result<String, EnrollmentError> {
    vault.decrypt(ciphertext).map_err(map_secret_error)
}

async fn record_online(devices: &DeviceRepository, device_id: Uuid) {
    let now = Utc::now();
    if let Err(error) = devices
        .update_connection(device_id, "online", Some(now), now)
        .await
    {
        tracing::error!(
            error = %error,
            device_id = %device_id,
            "could not record device reachability after enrollment"
        );
    }
}

fn map_secret_error(error: SecretError) -> EnrollmentError {
    tracing::error!(error = %error, "device secret vault failed");
    match error {
        SecretError::Unavailable => EnrollmentError::SecretUnavailable,
        SecretError::Corrupt => EnrollmentError::SecretCorrupt,
    }
}

enum CapturePause {
    Acquired,
    BeforeProvision,
    AfterFirstWrite,
    BeforeRelease,
}

async fn pause_capture(gate: Option<&CaptureLeaseGate>, phase: CapturePause) {
    let Some(gate) = gate else {
        return;
    };
    match phase {
        CapturePause::Acquired => {
            gate.arrive_acquired().await;
            gate.release_acquired().await;
        }
        CapturePause::BeforeProvision => {
            gate.arrive_before_provision().await;
            gate.release_before_provision().await;
        }
        CapturePause::AfterFirstWrite => {
            gate.arrive_after_first_write().await;
            gate.release_after_first_write().await;
        }
        CapturePause::BeforeRelease => {
            gate.arrive_before_release().await;
            gate.release_before_release().await;
        }
    }
}

async fn continue_capture_lease(
    users: &UserRepository,
    user_id: Uuid,
    generation: i64,
    gate: Option<&CaptureLeaseGate>,
    keep_lease: &AtomicBool,
) -> Result<(), EnrollmentError> {
    if let Err(error) = renew_capture_lease(users, user_id, generation, gate).await {
        if matches!(
            error,
            EnrollmentError::MatrixOperationStale | EnrollmentError::Unavailable
        ) {
            keep_lease.store(true, Ordering::Relaxed);
        }
        return Err(error);
    }
    Ok(())
}

async fn renew_capture_lease(
    users: &UserRepository,
    user_id: Uuid,
    generation: i64,
    gate: Option<&CaptureLeaseGate>,
) -> Result<(), EnrollmentError> {
    if gate.is_some_and(CaptureLeaseGate::renew_fails) {
        tracing::error!(user_id = %user_id, "capture lease was not renewed");
        return Err(EnrollmentError::Unavailable);
    }
    let now = Utc::now();
    match users
        .renew_matrix_operation(
            user_id,
            MatrixOperation::Provision,
            generation,
            now,
            now + CAPTURE_LEASE,
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(
            MatrixOperationLeaseError::Stale
            | MatrixOperationLeaseError::Inconsistent
            | MatrixOperationLeaseError::Expired,
        ) => Err(EnrollmentError::MatrixOperationStale),
        Err(MatrixOperationLeaseError::NotFound) => Err(EnrollmentError::UserNotFound),
        Err(error) => {
            tracing::error!(error = %error, user_id = %user_id, "capture lease was not renewed");
            Err(EnrollmentError::Unavailable)
        }
    }
}

async fn acquire_capture_lease(
    users: &UserRepository,
    user_id: Uuid,
    gate: Option<&CaptureLeaseGate>,
) -> Result<i64, EnrollmentError> {
    if gate.is_some_and(CaptureLeaseGate::acquire_fails) {
        tracing::error!(user_id = %user_id, "capture lease was not acquired");
        return Err(EnrollmentError::Unavailable);
    }
    let now = Utc::now();
    match users
        .acquire_matrix_operation(
            user_id,
            MatrixOperation::Provision,
            now,
            now + CAPTURE_LEASE,
        )
        .await
    {
        Ok(lease) => Ok(lease.generation),
        Err(MatrixOperationLeaseError::DeletionStarted) => Err(EnrollmentError::DeletionInProgress),
        Err(MatrixOperationLeaseError::Busy) => Err(EnrollmentError::MatrixOperationBusy),
        Err(MatrixOperationLeaseError::NotFound) => Err(EnrollmentError::UserNotFound),
        Err(error) => {
            tracing::error!(error = %error, user_id = %user_id, "capture lease was not acquired");
            Err(EnrollmentError::Unavailable)
        }
    }
}

async fn record_provision(
    device_users_repo: &DeviceUserRepository,
    user_id: Uuid,
    mapping_id: Uuid,
    generation: i64,
    gate: Option<&CaptureLeaseGate>,
) -> Result<(), EnrollmentError> {
    if gate.is_some_and(CaptureLeaseGate::validation_fails) {
        tracing::error!(user_id = %user_id, "provision lease could not be checked before provisioning");
        return Err(EnrollmentError::Unavailable);
    }
    match device_users_repo
        .mark_provisioned_for_provision_lease(user_id, mapping_id, generation, Utc::now())
        .await
    {
        Ok(()) => Ok(()),
        Err(MatrixOperationLeaseError::Stale | MatrixOperationLeaseError::Inconsistent) => {
            Err(EnrollmentError::MatrixOperationStale)
        }
        Err(MatrixOperationLeaseError::NotFound) => Err(EnrollmentError::UserNotFound),
        Err(MatrixOperationLeaseError::Database(_)) => {
            tracing::error!(user_id = %user_id, "provision lease could not be checked before provisioning");
            Err(EnrollmentError::Unavailable)
        }
        Err(error) => {
            tracing::error!(error = %error, user_id = %user_id, "provision lease could not be checked before provisioning");
            Err(EnrollmentError::Unavailable)
        }
    }
}

async fn release_capture_lease(
    users: &UserRepository,
    user_id: Uuid,
    generation: i64,
    gate: Option<&CaptureLeaseGate>,
) {
    pause_capture(gate, CapturePause::BeforeRelease).await;
    match users
        .release_matrix_operation(user_id, MatrixOperation::Provision, generation)
        .await
    {
        Ok(()) => {}
        Err(MatrixOperationLeaseError::Stale | MatrixOperationLeaseError::Inconsistent) => {
            tracing::info!(
                user_id = %user_id,
                generation,
                "capture lease release left the current lease unchanged"
            );
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                user_id = %user_id,
                generation,
                "capture lease release failed"
            );
        }
    }
}

enum InitialSet {
    Send,
    Skip,
    Block,
}

/// The capture path's first `users?action=set`.
///
/// A succeeded or failed job is not `provisioned_at`. Those rows stay after
/// the worker finishes. Pending, claimed, and retry jobs still send
/// `set_user` from the worker, so capture stops instead of writing at the
/// same time. A finished job with no `provisioned_at` also stops capture:
/// this path does not treat that row as proof the user is on the device.
fn initial_set_user(provisioned: bool, statuses: &[String]) -> InitialSet {
    let active = statuses.iter().any(|status| {
        matches!(
            status.as_str(),
            STATUS_PENDING | STATUS_CLAIMED | STATUS_RETRY
        )
    });
    if active {
        return InitialSet::Block;
    }
    let finished = statuses
        .iter()
        .any(|status| matches!(status.as_str(), STATUS_FAILED | STATUS_SUCCEEDED));
    if finished && !provisioned {
        return InitialSet::Block;
    }
    if provisioned {
        return InitialSet::Skip;
    }
    InitialSet::Send
}

fn map_job_error(error: SyncJobError) -> EnrollmentError {
    tracing::error!(error = %error, "sync job lookup failed during enrollment");
    EnrollmentError::Unavailable
}

fn map_db_error(error: DatabaseError) -> EnrollmentError {
    if error.is_unique_violation() {
        return EnrollmentError::Duplicate;
    }
    tracing::error!(error = %error, "enrollment persistence failed");
    EnrollmentError::Unavailable
}

fn map_device_user_error(error: DeviceUserError) -> EnrollmentError {
    match error {
        DeviceUserError::UserNotFound => EnrollmentError::UserNotFound,
        DeviceUserError::DeviceNotFound => EnrollmentError::DeviceNotFound,
        DeviceUserError::SequenceExhausted => EnrollmentError::InvalidArgument,
        DeviceUserError::NotFound | DeviceUserError::Duplicate | DeviceUserError::Unavailable => {
            EnrollmentError::Unavailable
        }
    }
}

fn map_credential_error(error: credentials::CredentialError) -> EnrollmentError {
    match error {
        credentials::CredentialError::UserNotFound => EnrollmentError::UserNotFound,
        credentials::CredentialError::SecretUnavailable => EnrollmentError::SecretUnavailable,
        credentials::CredentialError::SecretCorrupt => EnrollmentError::SecretCorrupt,
        credentials::CredentialError::InvalidType | credentials::CredentialError::InvalidValue => {
            EnrollmentError::InvalidType
        }
        _ => EnrollmentError::Unavailable,
    }
}

fn map_matrix_error(error: MatrixAdapterError) -> EnrollmentError {
    match error {
        MatrixAdapterError::Timeout => EnrollmentError::Timeout,
        MatrixAdapterError::Unreachable => EnrollmentError::Unreachable,
        MatrixAdapterError::AuthFailed => EnrollmentError::AuthFailed,
        MatrixAdapterError::BadResponse => EnrollmentError::BadResponse,
        MatrixAdapterError::InvalidTarget | MatrixAdapterError::InvalidArgument => {
            EnrollmentError::InvalidArgument
        }
        MatrixAdapterError::ApiError { code } => EnrollmentError::ApiError { code },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_set_follows_provisioned_at_and_every_job_status() {
        let none: &[String] = &[];
        assert!(matches!(initial_set_user(false, none), InitialSet::Send));
        assert!(matches!(initial_set_user(true, none), InitialSet::Skip));

        for status in [STATUS_PENDING, STATUS_CLAIMED, STATUS_RETRY] {
            let rows = vec![status.to_string()];
            assert!(matches!(initial_set_user(false, &rows), InitialSet::Block));
            assert!(matches!(initial_set_user(true, &rows), InitialSet::Block));
        }
        for status in [STATUS_FAILED, STATUS_SUCCEEDED] {
            let rows = vec![status.to_string()];
            assert!(matches!(initial_set_user(false, &rows), InitialSet::Block));
            assert!(matches!(initial_set_user(true, &rows), InitialSet::Skip));
        }
    }

    #[test]
    fn response_code_16_means_the_reader_is_busy() {
        assert!(reader_is_busy(&MatrixAdapterError::ApiError {
            code: DEVICE_BUSY
        }));
        assert!(!reader_is_busy(&MatrixAdapterError::ApiError { code: 15 }));
        assert!(!reader_is_busy(&MatrixAdapterError::Timeout));
    }

    #[test]
    fn card_type_label_round_trip() {
        use crate::matrix::{MatrixCardType, MatrixIdentifierType};
        let parsed = MatrixCardType::parse("mifare_4k").unwrap();
        assert_eq!(parsed, MatrixCardType::Mifare4K);
        assert_eq!(
            MatrixIdentifierType::parse("custom"),
            Some(MatrixIdentifierType::Custom)
        );
    }
}
