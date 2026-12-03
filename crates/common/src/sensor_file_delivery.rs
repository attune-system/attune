//! Manager-only delivery of an allocated sensor file.
use crate::{
    auth::jwt::{Claims, JwtConfig, TokenType},
    models::{Id, SensorWorkloadFence},
    Error, Result,
};
use chrono::Utc;
use serde::Serialize;
use serde_json::Value;

pub const SCOPE: &str = "sensor_file_delivery";
pub const STAGED_UPLOAD_HEADER: &str = "x-attune-sensor-staged-upload";
pub const STAGED_UPLOAD_RECEIPT_REQUIRED: &str = "A verified staged upload receipt is required";
/// Whole seconds remaining on a committed, extendable staging reservation.
pub const STAGED_RESERVATION_REMAINING_HEADER: &str = "x-attune-staged-reservation-seconds";
pub const TOKEN_TTL: std::time::Duration = std::time::Duration::from_secs(60 * 60);
pub const STAGED_UPLOAD_RENEW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const AUDIENCE: &str = "attune:sensor-file-delivery";

#[derive(Serialize)]
struct DeliveryClaims<'a> {
    #[serde(flatten)]
    claims: &'a Claims,
    aud: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct SensorFileDelivery {
    pub sensor_id: Id,
    pub sensor_ref: String,
    pub fence: SensorWorkloadFence,
    pub version: Id,
}

impl SensorFileDelivery {
    fn from_metadata(metadata: &Value) -> Option<Self> {
        let fields = metadata.as_object()?;
        let fence = fields.get("fence")?.as_object()?;
        if fields.len() != 4 || fence.len() != 4 {
            return None;
        }
        Some(Self {
            sensor_id: fields.get("sensor_id")?.as_i64()?,
            sensor_ref: fields.get("sensor_ref")?.as_str()?.to_owned(),
            fence: SensorWorkloadFence {
                workload_id: fence.get("workload_id")?.as_i64()?,
                worker_id: fence.get("worker_id")?.as_i64()?,
                worker_instance: fence.get("worker_instance")?.as_str()?.parse().ok()?,
                generation: fence.get("generation")?.as_i64()?,
            },
            version: fields.get("version")?.as_i64()?,
        })
    }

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
    if claims.token_type != TokenType::Worker {
        return Err(denied());
    }
    let delivery = claims
        .metadata
        .as_ref()
        .and_then(SensorFileDelivery::from_metadata)
        .ok_or_else(denied)?;
    if !delivery.validates(&claims.sub) {
        return Err(denied());
    }
    Ok(Some(delivery))
}

pub fn validate_token(token: &str, config: &JwtConfig) -> Result<Claims> {
    // The generic JWT validator, including older API replicas, rejects this
    // audience. Only the file-delivery consumer opts in to acceptance.
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    validation.set_audience(&[AUDIENCE]);
    validation.set_required_spec_claims(&["exp", "aud"]);
    let claims = jsonwebtoken::decode::<Claims>(
        token,
        &jsonwebtoken::DecodingKey::from_secret(config.secret.as_bytes()),
        &validation,
    )
    .map_err(|_| Error::PermissionDenied("Invalid sensor file delivery token".into()))?
    .claims;
    credential(&claims)?
        .ok_or_else(|| Error::PermissionDenied("Sensor file delivery scope required".into()))?;
    Ok(claims)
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
        exp: now.timestamp() + TOKEN_TTL.as_secs() as i64,
        token_type: TokenType::Worker,
        scope: Some(SCOPE.into()),
        metadata: Some(serde_json::to_value(delivery).map_err(|_| denied())?),
    };
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &DeliveryClaims {
            claims: &claims,
            aud: AUDIENCE,
        },
        &jsonwebtoken::EncodingKey::from_secret(config.secret.as_bytes()),
    )
    .map_err(|_| Error::PermissionDenied("Unable to sign sensor file delivery credential".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn signed_delivery_round_trips_and_requires_exact_metadata() {
        crate::auth::crypto_provider::install();
        let expected = SensorFileDelivery {
            sensor_id: 11,
            sensor_ref: "test.sensor".into(),
            fence: SensorWorkloadFence {
                workload_id: 12,
                worker_id: 13,
                worker_instance: uuid::Uuid::new_v4(),
                generation: 14,
            },
            version: 15,
        };
        let config = JwtConfig::default();
        let token = mint(&expected, "13", &config).unwrap();
        assert!(crate::auth::jwt::validate_token(&token, &config).is_err());
        let claims = validate_token(&token, &config).unwrap();
        let parsed = credential(&claims).unwrap().unwrap();
        assert_eq!(parsed.sensor_id, expected.sensor_id);
        assert_eq!(parsed.sensor_ref, expected.sensor_ref);
        assert_eq!(parsed.fence, expected.fence);
        assert_eq!(parsed.version, expected.version);

        let metadata = claims.metadata.as_ref().unwrap();
        for (path, value) in [
            ("/version", json!("15")),
            ("/sensor_ref", json!("")),
            ("/fence/generation", json!(0)),
            ("/fence/worker_instance", json!("invalid UUID")),
            ("/fence/worker_instance", json!(uuid::Uuid::nil())),
            ("/fence/worker_id", json!(99)),
        ] {
            let mut invalid = claims.clone();
            *invalid
                .metadata
                .as_mut()
                .unwrap()
                .pointer_mut(path)
                .unwrap() = value;
            assert!(credential(&invalid).is_err(), "{path}");
        }
        for malformed in [
            json!(null),
            json!([]),
            json!({"sensor_id": 11, "sensor_ref": "test.sensor", "version": 15}),
            {
                let mut extra = metadata.clone();
                extra["unexpected"] = json!(true);
                extra
            },
            {
                let mut extra = metadata.clone();
                extra["fence"]["unexpected"] = json!(true);
                extra
            },
        ] {
            let mut invalid = claims.clone();
            invalid.metadata = Some(malformed);
            assert!(credential(&invalid).is_err());
        }
    }
}
