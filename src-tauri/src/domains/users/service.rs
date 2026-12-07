use chrono::Utc;
use uuid::Uuid;

use crate::database::models::UserRecord;
use crate::database::repositories::UserRepository;
use crate::database::DatabaseError;

use super::{
    activate, deactivate, display_photo_type, new_user, update_username, User, UserError,
    UserFacePhoto, UserStatus,
};

pub async fn create_user(repo: &UserRepository, username: &str) -> Result<User, UserError> {
    let user = new_user(username, Uuid::new_v4(), Utc::now())?;
    repo.insert(&to_record(&user)).await.map_err(map_db_error)?;
    tracing::info!(user_id = %user.id, command = "create_user", "created user");
    Ok(user)
}

/// Keep a display picture on this person. Anything that is not JPEG or PNG is ignored.
pub async fn save_face_photo(
    repo: &UserRepository,
    id: Uuid,
    image: &[u8],
) -> Result<bool, UserError> {
    if display_photo_type(image).is_none() {
        return Ok(false);
    }
    let saved = repo
        .save_face_photo(id, image)
        .await
        .map_err(map_db_error)?;
    if saved {
        tracing::info!(user_id = %id, bytes = image.len(), "face photo saved");
    }
    Ok(saved)
}

/// Picture for one open person record. List queries do not load it.
pub async fn face_photo(
    repo: &UserRepository,
    id: Uuid,
) -> Result<Option<UserFacePhoto>, UserError> {
    let Some(bytes) = repo.face_photo(id).await.map_err(map_db_error)? else {
        return Ok(None);
    };
    let Some(content_type) = display_photo_type(&bytes) else {
        tracing::warn!(user_id = %id, "stored face photo was not a picture");
        return Ok(None);
    };
    Ok(Some(UserFacePhoto {
        content_type: content_type.to_string(),
        bytes,
    }))
}

pub async fn list_users(repo: &UserRepository) -> Result<Vec<User>, UserError> {
    repo.list()
        .await
        .map_err(map_db_error)?
        .into_iter()
        .map(from_record)
        .collect()
}

pub async fn update_user(
    repo: &UserRepository,
    id: Uuid,
    username: &str,
) -> Result<User, UserError> {
    let user = load_user(repo, id).await?;
    let user = update_username(user, username, Utc::now())?;
    save_user(repo, &user).await
}

pub async fn activate_user(repo: &UserRepository, id: Uuid) -> Result<User, UserError> {
    let user = load_user(repo, id).await?;
    let user = activate(user, Utc::now());
    save_user(repo, &user).await
}

pub async fn deactivate_user(repo: &UserRepository, id: Uuid) -> Result<User, UserError> {
    let user = load_user(repo, id).await?;
    let user = deactivate(user, Utc::now());
    save_user(repo, &user).await
}

async fn load_user(repo: &UserRepository, id: Uuid) -> Result<User, UserError> {
    let record = repo
        .find_by_id(id)
        .await
        .map_err(map_db_error)?
        .ok_or(UserError::NotFound)?;
    from_record(record)
}

async fn save_user(repo: &UserRepository, user: &User) -> Result<User, UserError> {
    let saved = repo
        .save(&to_record(user))
        .await
        .map_err(map_db_error)?
        .ok_or(UserError::NotFound)?;
    tracing::info!(user_id = %user.id, "saved user");
    from_record(saved)
}

fn to_record(user: &User) -> UserRecord {
    UserRecord {
        id: user.id,
        username: user.username.clone(),
        status: user.status.as_str().to_string(),
        matrix_user_id: user.matrix_user_id.clone(),
        short_name: user.short_name.clone(),
        full_name: user.full_name.clone(),
        reference_id: user.reference_id,
        created_at: user.created_at,
        updated_at: user.updated_at,
    }
}

fn from_record(record: UserRecord) -> Result<User, UserError> {
    Ok(User {
        id: record.id,
        username: record.username,
        status: UserStatus::parse(&record.status)?,
        matrix_user_id: record.matrix_user_id,
        short_name: record.short_name,
        full_name: record.full_name,
        reference_id: record.reference_id,
        created_at: record.created_at,
        updated_at: record.updated_at,
    })
}

fn map_db_error(error: DatabaseError) -> UserError {
    tracing::error!(error = %error, "users persistence failed");
    UserError::Unavailable
}
