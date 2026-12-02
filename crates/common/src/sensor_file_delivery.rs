//! Manager-only delivery of an allocated sensor file.
use crate::{
    auth::jwt::{Claims, JwtConfig, TokenType},
    models::{Id, SensorWorkloadFence},
    Error, Result,
};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};

pub const SCOPE: &str = "sensor_file_delivery";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SensorFileDelivery {
    pub sensor_id: Id,
    pub sensor_ref: String,
    pub fence: SensorWorkloadFence,
    pub version: Id,
}

impl SensorFileDelivery {
    fn validates(&self, worker: &str) -> bool {
        self.sensor_id > 0
            && !self.sensor_ref.is_empty()
            && self.fence.workload_id > 0
            && self.fence.generation > 0
            && self.fence.worker_id > 0
            && !self.fence.worker_instance.is_nil()
            && self.version > 0
            && worker == self.fence.worker_id.to_string()
    }
}

pub fn credential(claims: &Claims) -> Result<Option<SensorFileDelivery>> {
    if claims.scope.as_deref() != Some(SCOPE) {
        return Ok(None);
    }
    let denied = || Error::PermissionDenied("Invalid sensor file delivery credential".into());
    let delivery: SensorFileDelivery =
        serde_json::from_value(claims.metadata.clone().unwrap_or_default())
            .map_err(|_| denied())?;
    if claims.token_type != TokenType::Worker || !delivery.validates(&claims.sub) {
        return Err(denied());
    }
    Ok(Some(delivery))
}

pub(crate) fn mint(
    delivery: &SensorFileDelivery,
    worker: &str,
    config: &JwtConfig,
) -> Result<String> {
    let denied = || Error::PermissionDenied("Invalid sensor file delivery binding".into());
    if !delivery.validates(worker) {
        return Err(denied());
    }
    let now = Utc::now();
    let claims = Claims {
        sub: worker.into(),
        login: SCOPE.into(),
        iat: now.timestamp(),
        exp: (now + Duration::hours(1)).timestamp(),
        token_type: TokenType::Worker,
        scope: Some(SCOPE.into()),
        metadata: Some(serde_json::to_value(delivery).map_err(|_| denied())?),
    };
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(config.secret.as_bytes()),
    )
    .map_err(|_| Error::PermissionDenied("Unable to sign sensor file delivery credential".into()))
}
