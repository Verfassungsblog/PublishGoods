use rocket::http::{ContentType, Status};
use rocket::response::Responder;
use rocket::{Request, Response};
use serde::Serialize;
use std::io::{Cursor, Error, ErrorKind};

/// Attempts to parse a string as a UUID.
///
/// Returns `Ok(uuid)` if the input string is a valid UUID.
/// Otherwise, logs the error and returns an `ApiError::BadRequest` wrapped as JSON.
///
/// # Arguments
/// * `uuid` - String slice containing the UUID to be parsed.
pub fn parse_uuid(uuid: &str) -> Result<uuid::Uuid, ApiError> {
    match uuid::Uuid::parse_str(uuid) {
        Ok(uuid) => Ok(uuid),
        Err(e) => {
            eprintln!("Couldn't parse UUID: {}", e);
            Err(ApiErrorType::UnparsableParameter("uuid".to_string()).into())
        }
    }
}
/// Represents the new standard API result type, holding either a valid response or an error.
pub type APIResult<T> = Result<APIResponse<T>, ApiError>;

/// Enumeration of possible new-style API error types.
#[derive(Serialize, Debug, Clone)]
pub enum ApiErrorType {
    /// Session invalid or expired
    Unauthorized,
    /// The session is valid, but the user lacks permission for this action.
    Forbidden(String),
    /// A request parameter could not be parsed. Contains the parameter name.
    UnparsableParameter(String),
    /// The request couldn't be fulfilled due to user error, see string
    BadRequest(String),
    /// The requested resource does not exist. Contains the resource name.
    ResourceNotFound(String),
    /// e.g. Folder/File with this name already exists
    Conflict(String),
    /// Values sent by the client violate constraints. Contains the errors, structured as the
    /// endpoint describes (e.g. by field).
    InvalidValues(serde_json::Value),
    /// Fields being edited by someone else (see `projects::collab`), by section id and field
    /// name with their holder.
    FieldsLocked(serde_json::Value),
    /// A generic internal server error.
    InternalServerError,
    /// Arbitrary error, contains a message.
    Other(String),
}

/// The new-style API error object for JSON responses.
#[derive(Debug, Serialize, Clone)]
pub struct ApiError {
    /// The type/category of the error.
    pub error: ApiErrorType,
    /// Optional detailed error description for clients.
    pub error_description: Option<String>,
}

impl ApiError {
    /// Creates a new `NewApiError` with the given error type and optional description.
    ///
    /// # Arguments
    /// * `error_type` - Kind of error as `NewApiErrorType`.
    /// * `error_description` - Optional detailed error description.
    pub fn new(error_type: ApiErrorType, error_description: Option<String>) -> Self {
        ApiError {
            error: error_type,
            error_description,
        }
    }

    /// The HTTP status this error is answered with.
    pub fn status(&self) -> Status {
        match self.error {
            ApiErrorType::Unauthorized => Status::Unauthorized,
            ApiErrorType::Forbidden(_) => Status::Forbidden,
            ApiErrorType::UnparsableParameter(_) => Status::BadRequest,
            ApiErrorType::BadRequest(_) => Status::BadRequest,
            ApiErrorType::ResourceNotFound(_) => Status::NotFound,
            ApiErrorType::Conflict(_) => Status::Conflict,
            ApiErrorType::InvalidValues(_) => Status::UnprocessableEntity,
            ApiErrorType::FieldsLocked(_) => Status::Conflict,
            ApiErrorType::InternalServerError => Status::InternalServerError,
            ApiErrorType::Other(_) => Status::ImATeapot,
        }
    }
}

/// Allows Rocket to send `ApiError` as a JSON response, with status code selected based on the error type.
impl<'r> Responder<'r, 'static> for ApiError {
    fn respond_to(self, _request: &'r Request<'_>) -> rocket::response::Result<'static> {
        debug!("Responding with error {:?}", self.error);

        let status = self.status();

        let mut response = Response::new();
        let serialized_body = serde_json::to_string(&self).unwrap();
        response.set_sized_body(serialized_body.len(), Cursor::new(serialized_body));
        response.set_status(status);
        response.set_header(ContentType::JSON);

        Ok(response)
    }
}

/// Converts error types to a detailed `NewApiError` instance, filling error descriptions with standard text.
impl From<ApiErrorType> for ApiError {
    fn from(value: ApiErrorType) -> Self {
        let error_description = match &value{
            ApiErrorType::Unauthorized => Some("You session is invalid or expired. Please login.".to_string()),
            ApiErrorType::Forbidden(msg) => Some(format!("Forbidden: {}", msg)),
            ApiErrorType::UnparsableParameter(parameter) => Some(format!("Value of parameter {} is not parsable.", parameter)),
            ApiErrorType::BadRequest(msg) => Some(format!("Bad request: {}", msg)),
            ApiErrorType::ResourceNotFound(resource_name) => Some(format!("The requested resource {} couldn't be found.", resource_name)),
            ApiErrorType::Conflict(msg) => Some(format!("Conflict: {}", msg)),
            ApiErrorType::InvalidValues(_) => Some("Some values are invalid.".to_string()),
            ApiErrorType::FieldsLocked(_) => Some("Some fields are being edited by someone else.".to_string()),
            ApiErrorType::InternalServerError => Some("An interal error occured. Please contact the administrator if this problem persists.".to_string()),
            ApiErrorType::Other(_) => None,
        };

        ApiError {
            error: value,
            error_description,
        }
    }
}

/// Converts UUID parsing errors into a standardized API error indicating the parameter was unparsable.
impl From<uuid::Error> for ApiError {
    fn from(_value: uuid::Error) -> Self {
        ApiErrorType::UnparsableParameter("uuid".to_string()).into()
    }
}

/// Converts sqlx-repository-layer errors to the API error response format.
impl From<crate::db::repositories::DbError> for ApiError {
    fn from(value: crate::db::repositories::DbError) -> Self {
        use crate::db::repositories::DbError;
        match value {
            DbError::NotFound(resource) => {
                ApiErrorType::ResourceNotFound(resource.to_string()).into()
            }
            DbError::Conflict(msg) => ApiErrorType::Conflict(msg).into(),
            DbError::Sqlx(err) => {
                error!("Database error: {:?}", err);
                ApiErrorType::InternalServerError.into()
            }
            DbError::Io(err) => Self::from(err),
        }
    }
}

impl From<std::io::Error> for ApiError {
    fn from(value: Error) -> Self {
        match value.kind() {
            ErrorKind::NotFound => {
                warn!("IO Not Found error: {:?}", value);
                ApiErrorType::ResourceNotFound(String::from("path")).into()
            }
            _ => {
                error!("Internal Server Error: {:?}", value);
                ApiErrorType::InternalServerError.into()
            }
        }
    }
}

/// New-style standard API response wrapping a serializable data result.
#[derive(Serialize, Debug)]
pub struct APIResponse<T: Serialize> {
    /// The actual returned value/data as part of the response.
    data: T,
}

impl<'r, T: Serialize + std::fmt::Debug> Responder<'r, 'static> for APIResponse<T> {
    /// Implements Rocket responder for `NewAPIResponse`, returning JSON data and HTTP 200.
    fn respond_to(self, _request: &'r Request<'_>) -> rocket::response::Result<'static> {
        let mut response = Response::new();
        let serialized_body = serde_json::to_string(&self).unwrap();
        response.set_sized_body(serialized_body.len(), Cursor::new(serialized_body));
        response.set_status(Status::Ok);
        response.set_header(ContentType::JSON);

        Ok(response)
    }
}

/// Allows convenient implicit conversion from a serializable value to a `APIResponse` for API return types.
impl<T: Serialize> From<T> for APIResponse<T> {
    fn from(value: T) -> Self {
        APIResponse { data: value }
    }
}

impl ApiError {
    /// 422 with `errors` (serialized) as [`ApiErrorType::InvalidValues`]
    pub fn invalid_values(errors: impl Serialize) -> Self {
        ApiErrorType::InvalidValues(serde_json::to_value(errors).expect("serializable")).into()
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(value: reqwest::Error) -> Self {
        error!("Reqwest Error: {:?}", value);
        ApiErrorType::InternalServerError.into()
    }
}

impl From<lettre::address::AddressError> for ApiError {
    fn from(value: lettre::address::AddressError) -> Self {
        debug!("Invalid E-Mail Address: {}", value);
        ApiErrorType::UnparsableParameter("email".to_string()).into()
    }
}
