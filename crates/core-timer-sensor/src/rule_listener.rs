//! Rule Lifecycle Listener
//!
//! Listens for rule lifecycle events from the notifier WebSocket stream and
//! manages timer instances accordingly.

use crate::api_client::{ActiveRuleSnapshot, ApiClient};
use crate::timer_manager::TimerManager;
use crate::types::{RuleLifecycleEvent, TimerConfig};
use crate::url_safety::url_for_log;
use anyhow::{Context, Result};
use base64::{engine::general_purpose, Engine as _};
use chrono::Utc;
use futures::{SinkExt, StreamExt};
use serde_json::Value as JsonValue;
use std::time::Instant;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{lookup_host, TcpStream};
use tokio::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, Request};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async, connect_async, WebSocketStream};
use tracing::{debug, error, info, warn};

const TIMER_TRIGGER_REFS: &[&str] = &[
    "core.intervaltimer",
    "core.crontimer",
    "core.datetimetimer",
    "core.rruletimer",
];
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(30);
const HEALTHY_SESSION_RESET_THRESHOLD: Duration = Duration::from_secs(30);
const UNAUTHORIZED_SUBSCRIPTION_ERROR_MESSAGE: &str =
    "Unauthorized to subscribe to requested filter";

/// Rule lifecycle listener
pub struct RuleLifecycleListener {
    notifier_ws_url: String,
    allow_insecure_notifier_ws: bool,
    sensor_ref: String,
    api_client: ApiClient,
    timer_manager: TimerManager,
}

impl RuleLifecycleListener {
    /// Create a new rule lifecycle listener
    pub fn new(
        notifier_ws_url: String,
        allow_insecure_notifier_ws: bool,
        sensor_ref: String,
        api_client: ApiClient,
        timer_manager: TimerManager,
    ) -> Self {
        Self {
            notifier_ws_url,
            allow_insecure_notifier_ws,
            sensor_ref,
            api_client,
            timer_manager,
        }
    }

    /// Start listening for rule lifecycle events.
    ///
    /// This function keeps reconnecting on disconnect/error.
    pub async fn start(self) -> Result<()> {
        let mut backoff = INITIAL_RECONNECT_BACKOFF;

        loop {
            let session_started_at = Instant::now();
            let listen_result = self.connect_and_listen().await;
            let session_duration = session_started_at.elapsed();
            let healthy_session = is_healthy_session(&listen_result, session_duration);
            let reconnect_delay = reconnect_delay_for_session(backoff, healthy_session);

            match listen_result {
                Ok(()) => {
                    info!(
                        "Rule lifecycle websocket stream ended: operation=listen; reconnecting in {:?}",
                        reconnect_delay
                    );
                }
                Err(_) => {
                    warn!(
                        "Rule lifecycle websocket listener failed: operation=listen; reconnecting in {:?}",
                        reconnect_delay
                    );
                }
            }

            if healthy_session && backoff != INITIAL_RECONNECT_BACKOFF {
                info!(
                    "Resetting websocket reconnect backoff from {:?} to {:?} after healthy session ({:?})",
                    backoff, INITIAL_RECONNECT_BACKOFF, session_duration
                );
            }

            tokio::time::sleep(reconnect_delay).await;
            backoff = next_reconnect_backoff(backoff, healthy_session);
        }
    }

    async fn connect_and_listen(&self) -> Result<()> {
        let token = self.api_client.get_token().await;
        let lifecycle_trigger_refs = resolve_timer_lifecycle_trigger_refs(&token)?;
        let request = build_ws_request(&self.notifier_ws_url, &token)?;
        let uri = request.uri().clone();
        let endpoint = url_for_log(&uri.to_string());

        if uri.scheme_str() == Some("ws") {
            let (ws_stream, _response) = self.connect_plain_ws(request).await.map_err(|_| {
                anyhow::anyhow!("Failed to connect to notifier websocket at {}", endpoint)
            })?;
            self.run_ws_stream(ws_stream, &lifecycle_trigger_refs).await
        } else {
            let (ws_stream, _response) = connect_async(request).await.map_err(|_| {
                anyhow::anyhow!("Failed to connect to notifier websocket at {}", endpoint)
            })?;
            self.run_ws_stream(ws_stream, &lifecycle_trigger_refs).await
        }
    }

    async fn connect_plain_ws(
        &self,
        request: Request<()>,
    ) -> Result<(
        WebSocketStream<TcpStream>,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    )> {
        let uri = request.uri().clone();
        let host = uri
            .host()
            .ok_or_else(|| anyhow::anyhow!("Notifier websocket URL is missing a host"))?;
        let port = uri.port_u16().unwrap_or(80);

        let resolved_addrs: Vec<_> = lookup_host((host, port))
            .await
            .with_context(|| format!("Failed to resolve notifier host {}:{}", host, port))?
            .collect();

        if resolved_addrs.is_empty() {
            anyhow::bail!(
                "Notifier host {}:{} resolved to no socket addresses",
                host,
                port
            );
        }

        if !self.allow_insecure_notifier_ws && !all_addresses_are_loopback(&resolved_addrs) {
            anyhow::bail!(
                "Plaintext notifier websocket host {} resolved to a non-loopback address; use wss:// or explicitly allow insecure notifier websockets",
                host
            );
        }

        debug!(
            "Resolved notifier websocket host {}:{} to {:?}",
            host, port, resolved_addrs
        );

        let mut last_error = None;
        for addr in resolved_addrs {
            match TcpStream::connect(addr).await {
                Ok(stream) => {
                    debug!("Connected TCP stream to notifier websocket at {}", addr);
                    return client_async(request, stream).await.with_context(|| {
                        format!("WebSocket handshake failed after TCP connect to {}", addr)
                    });
                }
                Err(error) => {
                    debug!(
                        "Failed TCP connect to notifier websocket at {}: {}",
                        addr, error
                    );
                    last_error = Some((addr, error));
                }
            }
        }

        if let Some((addr, error)) = last_error {
            Err(anyhow::anyhow!(
                "Failed TCP connect to notifier websocket at {} (last error: {})",
                addr,
                error
            ))
        } else {
            unreachable!("resolved_addrs should not be empty");
        }
    }

    async fn run_ws_stream<S>(
        &self,
        mut ws_stream: WebSocketStream<S>,
        lifecycle_trigger_refs: &[String],
    ) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        info!(
            "Connected to notifier websocket for sensor {}",
            self.sensor_ref
        );

        for trigger_ref in lifecycle_trigger_refs {
            let subscribe = serde_json::json!({
                "type": "subscribe",
                "filter": format!("trigger_ref:{}", trigger_ref)
            });
            ws_stream
                .send(Message::Text(subscribe.to_string().into()))
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "Notifier websocket operation failed: operation=subscribe, trigger_ref={}",
                        trigger_ref
                    )
                })?;
        }

        self.reconcile_active_rules(lifecycle_trigger_refs).await?;

        while let Some(message) = ws_stream.next().await {
            match message {
                Ok(Message::Text(text)) => {
                    self.handle_ws_text(text.as_ref()).await?;
                }
                Ok(Message::Close(frame)) => {
                    let payload_bytes = frame
                        .as_ref()
                        .map(|frame| 2 + frame.reason.len())
                        .unwrap_or(0);
                    info!(
                        "Notifier websocket frame received: frame_type=close, operation=receive, payload_bytes={}",
                        payload_bytes
                    );
                    break;
                }
                Ok(Message::Binary(payload)) => {
                    debug!(
                        "Ignoring notifier websocket frame: frame_type=binary, operation=ignore, payload_bytes={}",
                        payload.len()
                    );
                }
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
                Ok(Message::Frame(_)) => {}
                Err(_) => {
                    return Err(anyhow::anyhow!(
                        "Notifier websocket operation failed: operation=receive"
                    ));
                }
            }
        }

        Ok(())
    }

    async fn handle_ws_text(&self, text: &str) -> Result<()> {
        let payload_bytes = text.len();
        let value: JsonValue = serde_json::from_str(text).map_err(|_| {
            anyhow::anyhow!(
                "Invalid notifier websocket frame: frame_type=invalid_json, operation=parse, payload_bytes={}",
                payload_bytes
            )
        })?;

        match value.get("type").and_then(|v| v.as_str()) {
            Some("welcome") => return Ok(()),
            Some("error") => {
                let message = value
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if message.contains(UNAUTHORIZED_SUBSCRIPTION_ERROR_MESSAGE) {
                    warn!(
                        "Notifier rejected a subscription; continuing with remaining authorized subscriptions: \
                         operation=subscribe, sensor_ref={}, frame_type=error, payload_bytes={}",
                        self.sensor_ref, payload_bytes
                    );
                    return Ok(());
                }
                return Err(anyhow::anyhow!(
                    "Notifier websocket error frame: frame_type=error, operation=receive, payload_bytes={}",
                    payload_bytes
                ));
            }
            Some("notification") => {}
            _ => {
                debug!(
                    "Ignoring notifier websocket frame: frame_type=unknown, operation=ignore, payload_bytes={}",
                    payload_bytes
                );
                return Ok(());
            }
        }

        let payload = value.get("payload").cloned().unwrap_or(JsonValue::Null);
        let Some(event) = parse_rule_lifecycle_payload(&payload) else {
            debug!(
                "Ignoring notifier websocket frame: frame_type=notification, \
                 operation=ignore_non_rule_lifecycle, payload_bytes={}",
                payload_bytes
            );
            return Ok(());
        };

        let (operation, rule_id) = rule_event_metadata(&event);
        if payload.get("auth_mode").and_then(JsonValue::as_str) == Some("deferred") {
            // Sensor notifications are invalidation hints, not configuration
            // delivery. Refetch through the generation-fenced API before
            // creating, updating, or removing timers.
            let token = self.api_client.get_token().await;
            let trigger_refs = resolve_timer_lifecycle_trigger_refs(&token)?;
            return self
                .reconcile_active_rules(&trigger_refs)
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "Failed to reconcile notifier websocket hint: frame_type=notification, \
                     operation={}, rule_id={}, payload_bytes={}",
                        operation,
                        rule_id,
                        payload_bytes
                    )
                });
        }
        self.handle_event(event).await.map_err(|_| {
            anyhow::anyhow!(
                "Failed to process notifier websocket frame: frame_type=notification, \
                 operation={}, rule_id={}, payload_bytes={}",
                operation,
                rule_id,
                payload_bytes
            )
        })
    }

    async fn reconcile_active_rules(&self, lifecycle_trigger_refs: &[String]) -> Result<()> {
        let trigger_refs: Vec<&str> = lifecycle_trigger_refs
            .iter()
            .map(std::string::String::as_str)
            .collect();
        let snapshot = self
            .api_client
            .list_active_rules_by_trigger_refs(&trigger_refs)
            .await
            .context("Failed to fetch active timer rules during websocket reconciliation")?;

        self.reconcile_rule_snapshot(snapshot).await
    }

    async fn reconcile_rule_snapshot(&self, snapshot: ActiveRuleSnapshot) -> Result<()> {
        let ActiveRuleSnapshot { rules, unavailable } = snapshot;
        let mut retained_rule_ids = unavailable;
        retained_rule_ids.extend(rules.iter().map(|rule| rule.id));

        info!(
            "Reconciling timer rules from snapshot after websocket connect: {} active rule(s)",
            rules.len()
        );

        for active_rule_id in self.timer_manager.active_rule_ids().await {
            if !retained_rule_ids.contains(&active_rule_id) {
                info!(
                    "Stopping timer for rule {} because it is no longer active in websocket reconciliation snapshot",
                    active_rule_id
                );
                self.timer_manager.stop_timer(active_rule_id).await;
            }
        }

        for rule in rules {
            let rule_id = rule.id;
            let _rule_ref = rule.r#ref;
            let trigger_ref = rule.trigger_ref;
            let trigger_params = rule.trigger_params;

            if self
                .start_timer_from_params(rule_id, &trigger_ref, Some(trigger_params))
                .await
                .is_err()
            {
                error!(
                    "Failed to restore timer during reconciliation: operation=restore_timer, \
                     rule_id={}",
                    rule_id
                );
                self.timer_manager.stop_timer(rule_id).await;
            }
        }

        Ok(())
    }

    /// Handle a rule lifecycle event
    async fn handle_event(&self, event: RuleLifecycleEvent) -> Result<()> {
        match event {
            RuleLifecycleEvent::RuleCreated {
                rule_id,
                trigger_type,
                trigger_params,
                enabled,
                ..
            } => {
                info!(
                    "Handling rule lifecycle event: operation=rule_created, rule_id={}",
                    rule_id
                );

                if enabled {
                    self.start_timer_from_params(rule_id, &trigger_type, trigger_params)
                        .await?;
                } else {
                    info!("Rule {} is disabled, not starting timer", rule_id);
                }
            }
            RuleLifecycleEvent::RuleEnabled {
                rule_id,
                trigger_type,
                trigger_params,
                ..
            } => {
                info!(
                    "Handling rule lifecycle event: operation=rule_enabled, rule_id={}",
                    rule_id
                );

                self.start_timer_from_params(rule_id, &trigger_type, trigger_params)
                    .await?;
            }
            RuleLifecycleEvent::RuleDisabled { rule_id, .. } => {
                info!(
                    "Handling rule lifecycle event: operation=rule_disabled, rule_id={}",
                    rule_id
                );

                self.timer_manager.stop_timer(rule_id).await;
            }
            RuleLifecycleEvent::RuleDeleted { rule_id, .. } => {
                info!(
                    "Handling rule lifecycle event: operation=rule_deleted, rule_id={}",
                    rule_id
                );

                self.timer_manager.stop_timer(rule_id).await;
            }
        }

        Ok(())
    }

    /// Start a timer from trigger parameters
    async fn start_timer_from_params(
        &self,
        rule_id: i64,
        trigger_ref: &str,
        trigger_params: Option<JsonValue>,
    ) -> Result<()> {
        let params = trigger_params.ok_or_else(|| {
            anyhow::anyhow!("Timer trigger requires trigger_params but none provided")
        })?;

        info!(
            "Parsing timer config: operation=parse_timer_config, rule_id={}",
            rule_id
        );

        let config = TimerConfig::from_trigger_params(trigger_ref, params).map_err(|_| {
            anyhow::anyhow!(
                "Failed to parse timer config: operation=parse_timer_config, rule_id={}",
                rule_id
            )
        })?;

        info!("Starting timer: operation=start_timer, rule_id={}", rule_id);

        self.timer_manager
            .start_timer(rule_id, config)
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "Failed to start timer: operation=start_timer, rule_id={}",
                    rule_id
                )
            })?;

        info!("Timer started successfully for rule {}", rule_id);

        Ok(())
    }
}

fn all_addresses_are_loopback(addresses: &[std::net::SocketAddr]) -> bool {
    addresses.iter().all(|address| address.ip().is_loopback())
}

fn resolve_timer_lifecycle_trigger_refs(token: &str) -> Result<Vec<String>> {
    let requested_refs = match sensor_trigger_refs_from_token(token) {
        Ok(Some(sensor_scope_refs)) => {
            let timer_scope_refs: Vec<String> = TIMER_TRIGGER_REFS
                .iter()
                .filter(|trigger_ref| {
                    sensor_scope_refs
                        .iter()
                        .any(|allowed| allowed == **trigger_ref)
                })
                .map(|trigger_ref| (*trigger_ref).to_string())
                .collect();

            let disallowed_timer_refs: Vec<&str> = TIMER_TRIGGER_REFS
                .iter()
                .copied()
                .filter(|trigger_ref| {
                    !sensor_scope_refs
                        .iter()
                        .any(|allowed| allowed == trigger_ref)
                })
                .collect();

            if !disallowed_timer_refs.is_empty() {
                warn!(
                    "Sensor token scope excludes some supported lifecycle trigger refs {:?}; \
                     this sensor will subscribe only to {:?}",
                    disallowed_timer_refs, timer_scope_refs
                );
            }

            timer_scope_refs
        }
        Ok(None) => {
            debug!(
                "Token for sensor websocket listener has no trigger_types scope metadata; \
                 subscribing to all lifecycle trigger refs supported by this sensor"
            );
            TIMER_TRIGGER_REFS
                .iter()
                .map(|trigger_ref| (*trigger_ref).to_string())
                .collect()
        }
        Err(error) => {
            warn!(
                "Failed to decode token trigger scope for sensor websocket listener: {}. \
                 Subscribing to all lifecycle trigger refs supported by this sensor.",
                error
            );
            TIMER_TRIGGER_REFS
                .iter()
                .map(|trigger_ref| (*trigger_ref).to_string())
                .collect()
        }
    };

    if requested_refs.is_empty() {
        anyhow::bail!(
            "Sensor token scope does not allow any lifecycle trigger refs supported by this sensor ({:?})",
            TIMER_TRIGGER_REFS
        );
    }

    Ok(requested_refs)
}

fn sensor_trigger_refs_from_token(token: &str) -> Result<Option<Vec<String>>> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("Invalid JWT format: missing payload"))?;
    let decoded = general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| general_purpose::STANDARD.decode(payload))
        .map_err(|error| anyhow::anyhow!("Failed to decode JWT payload: {}", error))?;

    let claims: JsonValue = serde_json::from_slice(&decoded)
        .map_err(|error| anyhow::anyhow!("Failed to parse JWT payload JSON: {}", error))?;

    let Some(trigger_types) = claims
        .get("metadata")
        .and_then(|metadata| metadata.get("trigger_types"))
        .and_then(JsonValue::as_array)
    else {
        return Ok(None);
    };

    let mut trigger_refs: Vec<String> = trigger_types
        .iter()
        .filter_map(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    trigger_refs.sort();
    trigger_refs.dedup();

    Ok(Some(trigger_refs))
}

fn build_ws_request(ws_url: &str, token: &str) -> Result<Request<()>> {
    let mut request = ws_url
        .into_client_request()
        .context("Failed to build websocket request")?;
    request
        .headers_mut()
        .insert(AUTHORIZATION, format!("Bearer {}", token).parse()?);
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        format!("attune.v1, attune.jwt.{}", token).parse()?,
    );
    Ok(request)
}

fn rule_event_metadata(event: &RuleLifecycleEvent) -> (&'static str, i64) {
    match event {
        RuleLifecycleEvent::RuleCreated { rule_id, .. } => ("rule_created", *rule_id),
        RuleLifecycleEvent::RuleEnabled { rule_id, .. } => ("rule_enabled", *rule_id),
        RuleLifecycleEvent::RuleDisabled { rule_id, .. } => ("rule_disabled", *rule_id),
        RuleLifecycleEvent::RuleDeleted { rule_id, .. } => ("rule_deleted", *rule_id),
    }
}

fn reconnect_delay_for_session(current_backoff: Duration, healthy_session: bool) -> Duration {
    if healthy_session {
        INITIAL_RECONNECT_BACKOFF
    } else {
        current_backoff
    }
}

fn next_reconnect_backoff(current_backoff: Duration, healthy_session: bool) -> Duration {
    if healthy_session {
        INITIAL_RECONNECT_BACKOFF
    } else {
        std::cmp::min(current_backoff * 2, MAX_RECONNECT_BACKOFF)
    }
}

fn is_healthy_session(listen_result: &Result<()>, session_duration: Duration) -> bool {
    listen_result.is_ok() && session_duration >= HEALTHY_SESSION_RESET_THRESHOLD
}

fn parse_rule_lifecycle_payload(payload: &JsonValue) -> Option<RuleLifecycleEvent> {
    let event_type = payload.get("event_type")?.as_str()?;
    let rule_id = payload.get("rule_id")?.as_i64()?;
    let rule_ref = payload.get("rule_ref")?.as_str()?.to_string();
    let trigger_ref = payload.get("trigger_ref")?.as_str()?.to_string();
    let trigger_params = payload.get("trigger_params").cloned();
    let active = payload
        .get("active")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let timestamp = Utc::now();

    match event_type {
        "rule.created" => Some(RuleLifecycleEvent::RuleCreated {
            rule_id,
            rule_ref,
            trigger_type: trigger_ref,
            trigger_params,
            enabled: active,
            timestamp,
        }),
        "rule.enabled" => Some(RuleLifecycleEvent::RuleEnabled {
            rule_id,
            rule_ref,
            trigger_type: trigger_ref,
            trigger_params,
            timestamp,
        }),
        "rule.disabled" => Some(RuleLifecycleEvent::RuleDisabled {
            rule_id,
            rule_ref,
            trigger_type: trigger_ref,
            timestamp,
        }),
        "rule.deleted" => Some(RuleLifecycleEvent::RuleDeleted {
            rule_id,
            rule_ref,
            trigger_type: trigger_ref,
            timestamp,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_client::ManagedRule;
    use std::collections::HashSet;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl Write for CapturedLogs {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    async fn test_listener() -> RuleLifecycleListener {
        let api_client = ApiClient::new("http://localhost:8080".to_string(), "token".to_string());
        let timer_manager = TimerManager::new(api_client.clone(), "core.timer_sensor".to_string())
            .await
            .unwrap();
        RuleLifecycleListener::new(
            "ws://localhost:8081/ws".to_string(), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test fixture using a loopback endpoint.
            false,
            "core.timer_sensor".to_string(),
            api_client,
            timer_manager,
        )
    }

    #[test]
    fn plaintext_dns_results_must_all_be_loopback() {
        let loopback = [
            "127.0.0.1:8081".parse().unwrap(),
            "[::1]:8081".parse().unwrap(),
        ];
        assert!(all_addresses_are_loopback(&loopback));

        let mixed = [
            "127.0.0.1:8081".parse().unwrap(),
            "192.0.2.1:8081".parse().unwrap(),
        ];
        assert!(!all_addresses_are_loopback(&mixed));
    }
    use base64::engine::general_purpose;

    fn test_token_with_trigger_types(trigger_types: Option<Vec<&str>>) -> String {
        let mut payload = serde_json::json!({
            "sub": "42",
            "token_type": "sensor"
        });
        if let Some(trigger_types) = trigger_types {
            payload["metadata"] = serde_json::json!({
                "trigger_types": trigger_types
            });
        }

        let payload_b64 = general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        format!("header.{}.signature", payload_b64)
    }

    #[test]
    fn test_resolve_timer_lifecycle_trigger_refs_scopes_to_token_metadata() {
        let token =
            test_token_with_trigger_types(Some(vec!["core.intervaltimer", "core.crontimer"]));

        let refs = resolve_timer_lifecycle_trigger_refs(&token).expect("scope should resolve");

        assert_eq!(
            refs,
            vec![
                "core.intervaltimer".to_string(),
                "core.crontimer".to_string()
            ]
        );
    }

    #[test]
    fn test_resolve_timer_lifecycle_trigger_refs_rejects_empty_timer_scope() {
        let token = test_token_with_trigger_types(Some(vec!["core.webhook"]));

        let result = resolve_timer_lifecycle_trigger_refs(&token);

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("does not allow any lifecycle trigger refs supported by this sensor"));
    }

    #[test]
    fn test_resolve_timer_lifecycle_trigger_refs_defaults_to_all_for_unscoped_tokens() {
        let token = test_token_with_trigger_types(None);

        let refs = resolve_timer_lifecycle_trigger_refs(&token).expect("scope should resolve");

        assert_eq!(
            refs,
            TIMER_TRIGGER_REFS
                .iter()
                .map(|trigger_ref| (*trigger_ref).to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_parse_rule_enabled_payload() {
        let payload = serde_json::json!({
            "event_type": "rule.enabled",
            "rule_id": 42,
            "rule_ref": "core.test_rule",
            "trigger_ref": "core.intervaltimer",
            "trigger_params": { "interval": 5, "unit": "seconds" },
            "active": true
        });
        let event = parse_rule_lifecycle_payload(&payload).expect("event should parse");
        match event {
            RuleLifecycleEvent::RuleEnabled {
                rule_id,
                rule_ref,
                trigger_type,
                trigger_params,
                ..
            } => {
                assert_eq!(rule_id, 42);
                assert_eq!(rule_ref, "core.test_rule");
                assert_eq!(trigger_type, "core.intervaltimer");
                assert_eq!(
                    trigger_params,
                    Some(serde_json::json!({ "interval": 5, "unit": "seconds" }))
                );
            }
            _ => panic!("expected RuleEnabled"),
        }
    }

    #[test]
    fn test_parse_rule_disabled_payload() {
        let payload = serde_json::json!({
            "event_type": "rule.disabled",
            "rule_id": 9,
            "rule_ref": "core.rule_off",
            "trigger_ref": "core.crontimer",
            "active": false
        });
        let event = parse_rule_lifecycle_payload(&payload).expect("event should parse");
        match event {
            RuleLifecycleEvent::RuleDisabled {
                rule_id,
                rule_ref,
                trigger_type,
                ..
            } => {
                assert_eq!(rule_id, 9);
                assert_eq!(rule_ref, "core.rule_off");
                assert_eq!(trigger_type, "core.crontimer");
            }
            _ => panic!("expected RuleDisabled"),
        }
    }

    #[test]
    fn test_parse_rule_deleted_payload() {
        let payload = serde_json::json!({
            "event_type": "rule.deleted",
            "rule_id": 12,
            "rule_ref": "core.rule_gone",
            "trigger_ref": "core.intervaltimer",
            "active": false
        });
        let event = parse_rule_lifecycle_payload(&payload).expect("event should parse");
        match event {
            RuleLifecycleEvent::RuleDeleted {
                rule_id,
                rule_ref,
                trigger_type,
                ..
            } => {
                assert_eq!(rule_id, 12);
                assert_eq!(rule_ref, "core.rule_gone");
                assert_eq!(trigger_type, "core.intervaltimer");
            }
            _ => panic!("expected RuleDeleted"),
        }
    }

    #[tokio::test]
    async fn test_reconcile_rule_snapshot_keeps_unchanged_timers_and_updates_per_rule() {
        let api_client = ApiClient::new("http://localhost:8080".to_string(), "token".to_string());
        let timer_manager = TimerManager::new(api_client.clone(), "core.timer_sensor".to_string())
            .await
            .unwrap();
        let listener = RuleLifecycleListener::new(
            "ws://localhost:8081/ws".to_string(), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test fixture using a loopback endpoint.
            false,
            "core.timer_sensor".to_string(),
            api_client,
            timer_manager.clone(),
        );

        timer_manager
            .start_timer(
                1,
                TimerConfig::Interval {
                    interval: 60,
                    unit: crate::types::TimeUnit::Seconds,
                },
            )
            .await
            .unwrap();
        timer_manager
            .start_timer(
                2,
                TimerConfig::Interval {
                    interval: 30,
                    unit: crate::types::TimeUnit::Seconds,
                },
            )
            .await
            .unwrap();

        let unchanged_job = timer_manager
            .job_uuid_for_rule(1)
            .await
            .expect("rule 1 timer should exist");
        timer_manager
            .start_timer(
                4,
                TimerConfig::Interval {
                    interval: 45,
                    unit: crate::types::TimeUnit::Seconds,
                },
            )
            .await
            .unwrap();

        listener
            .reconcile_rule_snapshot(ActiveRuleSnapshot {
                unavailable: HashSet::from([2]),
                rules: vec![
                    ManagedRule {
                        id: 1,
                        r#ref: "core.rule_1".to_string(),
                        trigger_ref: "core.intervaltimer".to_string(),
                        trigger_params: serde_json::json!({"interval": 60, "unit": "seconds"}),
                        enabled: true,
                    },
                    ManagedRule {
                        id: 3,
                        r#ref: "core.rule_3".to_string(),
                        trigger_ref: "core.intervaltimer".to_string(),
                        trigger_params: serde_json::json!({"interval": 15, "unit": "seconds"}),
                        enabled: true,
                    },
                ],
            })
            .await
            .unwrap();

        assert_eq!(timer_manager.timer_count().await, 3);
        assert_eq!(
            timer_manager.job_uuid_for_rule(1).await,
            Some(unchanged_job)
        );
        assert!(timer_manager.job_uuid_for_rule(2).await.is_some());
        assert!(timer_manager.job_uuid_for_rule(3).await.is_some());
        assert!(timer_manager.job_uuid_for_rule(4).await.is_none());

        timer_manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn deferred_rule_creation_refetches_authorized_rules_without_restarting_existing_timers()
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let serving = tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut bytes = [0; 1024];
                let count = stream.read(&mut bytes).await.unwrap();
                assert!(count > 0 && request.len() < 8192);
                request.extend_from_slice(&bytes[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            assert!(String::from_utf8_lossy(&request).starts_with(
                "GET /api/v1/rules?trigger_ref=core.intervaltimer&enabled=true&page=1&page_size=100 "
            ));
            let body = serde_json::json!({
                "items": [
                    {"id":1,"ref":"core.existing","trigger_ref":"core.intervaltimer",
                     "trigger_params":{"unit":"seconds","interval":60},"enabled":true},
                    {"id":2,"ref":"sandbox.new","trigger_ref":"core.intervaltimer",
                     "trigger_params":{"unit":"seconds","interval":120},"enabled":true}
                ],
                "pagination":{"page":1,"page_size":100,"total_items":2,"total_pages":1,"has_next":false}
            })
            .to_string();
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            ).as_bytes()).await.unwrap();
        });
        let claims = serde_json::json!({"metadata":{"trigger_types":["core.intervaltimer"]}});
        let token = format!(
            "header.{}.signature",
            general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let api_client = ApiClient::new(format!("http://{address}"), token);
        let timer_manager = TimerManager::new(api_client.clone(), "core.timer_sensor".into())
            .await
            .unwrap();
        timer_manager
            .start_timer(
                1,
                TimerConfig::Interval {
                    interval: 60,
                    unit: crate::types::TimeUnit::Seconds,
                },
            )
            .await
            .unwrap();
        let previous_job = timer_manager.job_uuid_for_rule(1).await;
        let listener = RuleLifecycleListener::new(
            "ws://localhost:8081/ws".into(),
            false,
            "core.timer_sensor".into(),
            api_client,
            timer_manager.clone(),
        );
        let result = tokio::time::timeout(Duration::from_secs(2), listener.handle_ws_text(
            r#"{"type":"notification","payload":{"auth_mode":"deferred","event_type":"rule.created","rule_id":2,"rule_ref":"sandbox.new","trigger_ref":"core.intervaltimer","enabled":true,"trigger_params":{"unit":"seconds","interval":1}}}"#
        )).await;
        let count = timer_manager.timer_count().await;
        let unchanged = timer_manager.job_uuid_for_rule(1).await == previous_job;
        let new_job = timer_manager.job_uuid_for_rule(2).await;
        timer_manager
            .start_timer(
                2,
                TimerConfig::Interval {
                    interval: 120,
                    unit: crate::types::TimeUnit::Seconds,
                },
            )
            .await
            .unwrap();
        let used_authorized_config =
            new_job.is_some() && timer_manager.job_uuid_for_rule(2).await == new_job;
        serving.abort();
        let _ = serving.await;
        timer_manager.shutdown().await.unwrap();
        result.unwrap().unwrap();
        assert_eq!(
            count, 2,
            "deferred creation must load the newly authorized rule"
        );
        assert!(unchanged, "existing timer cadence must not restart");
        assert!(
            used_authorized_config,
            "inline hint parameters must not configure timers"
        );
    }

    #[tokio::test]
    async fn test_error_frame_is_fatal() {
        let api_client = ApiClient::new("http://localhost:8080".to_string(), "token".to_string());
        let timer_manager = TimerManager::new(api_client.clone(), "core.timer_sensor".to_string())
            .await
            .unwrap();
        let listener = RuleLifecycleListener::new(
            "ws://localhost:8081/ws".to_string(), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test fixture using a loopback endpoint.
            false,
            "core.timer_sensor".to_string(),
            api_client,
            timer_manager,
        );

        let result = listener
            .handle_ws_text(r#"{"type":"error","message":"denied"}"#)
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("error frame"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn notifier_frame_errors_and_logs_exclude_secret_payloads() {
        const SECRET: &str = "sentinel-client-secret-should-never-appear";
        let listener = test_listener().await;
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer_buffer = Arc::clone(&captured);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .without_time()
            .with_ansi(false)
            .with_writer(move || CapturedLogs(Arc::clone(&writer_buffer)))
            .finish();
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);

        let unknown_frame = format!(
            r#"{{"type":"future_type","payload":{{"api_token":"{}"}}}}"#,
            SECRET
        );
        listener.handle_ws_text(&unknown_frame).await.unwrap();

        let unrelated_notification = format!(
            r#"{{"type":"notification","payload":{{"event_type":"other","password":"{}"}}}}"#,
            SECRET
        );
        listener
            .handle_ws_text(&unrelated_notification)
            .await
            .unwrap();

        let unauthorized_frame = format!(
            r#"{{"type":"error","message":"{}: {}"}}"#,
            UNAUTHORIZED_SUBSCRIPTION_ERROR_MESSAGE, SECRET
        );
        listener.handle_ws_text(&unauthorized_frame).await.unwrap();

        let lifecycle_notification = format!(
            r#"{{"type":"notification","payload":{{"event_type":"rule.created","rule_id":42,"rule_ref":"core.safe","trigger_ref":"core.intervaltimer","trigger_params":{{"interval":"{}","unit":"seconds"}},"active":true}}}}"#,
            SECRET
        );
        let error = listener
            .handle_ws_text(&lifecycle_notification)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            !error.contains(SECRET),
            "error contained notification payload"
        );
        assert!(error.contains("frame_type=notification"));
        assert!(error.contains("operation=rule_created"));
        assert!(error.contains(&format!("payload_bytes={}", lifecycle_notification.len())));

        let logs = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(!logs.contains(SECRET), "logs contained the secret payload");
        assert!(logs.contains("frame_type=unknown"));
        assert!(logs.contains("frame_type=notification"));
        assert!(logs.contains("frame_type=error"));
        assert!(logs.contains("payload_bytes="));

        let error_frame = format!(
            r#"{{"type":"error","message":"denied","credential":"{}"}}"#,
            SECRET
        );
        let error = listener
            .handle_ws_text(&error_frame)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            !error.contains(SECRET),
            "error contained the secret payload"
        );
        assert!(error.contains("frame_type=error"));
        assert!(error.contains(&format!("payload_bytes={}", error_frame.len())));

        let malformed_frame = format!(r#"{{"credential":"{}""#, SECRET);
        let error = listener
            .handle_ws_text(&malformed_frame)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            !error.contains(SECRET),
            "error contained malformed frame text"
        );
        assert!(error.contains("frame_type=invalid_json"));
        assert!(error.contains(&format!("payload_bytes={}", malformed_frame.len())));
    }

    #[tokio::test]
    async fn test_unauthorized_subscription_error_frame_is_non_fatal() {
        let api_client = ApiClient::new("http://localhost:8080".to_string(), "token".to_string());
        let timer_manager = TimerManager::new(api_client.clone(), "core.timer_sensor".to_string())
            .await
            .unwrap();
        let listener = RuleLifecycleListener::new(
            "ws://localhost:8081/ws".to_string(), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test fixture using a loopback endpoint.
            false,
            "core.timer_sensor".to_string(),
            api_client,
            timer_manager,
        );

        let result = listener
            .handle_ws_text(&format!(
                r#"{{"type":"error","message":"{}"}}"#,
                UNAUTHORIZED_SUBSCRIPTION_ERROR_MESSAGE
            ))
            .await;

        assert!(result.is_ok());
    }

    #[test]
    fn test_build_ws_request_includes_header_and_subprotocol_auth() {
        let request = build_ws_request("ws://notifier:8081/ws", "abc.def.ghi").unwrap(); // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Request-construction test does not open a connection.

        assert_eq!(request.uri().to_string(), "ws://notifier:8081/ws"); // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Assertion for the request-construction fixture.
        assert_eq!(
            request.headers().get(AUTHORIZATION).unwrap(),
            "Bearer abc.def.ghi"
        );
        assert_eq!(
            request.headers().get("Sec-WebSocket-Protocol").unwrap(),
            "attune.v1, attune.jwt.abc.def.ghi"
        );
        assert!(request.headers().get("Sec-WebSocket-Key").is_some());
    }

    #[test]
    fn test_parse_ignores_unknown_event_type() {
        let payload = serde_json::json!({
            "event_type": "execution.completed",
            "rule_id": 1,
            "rule_ref": "core.other",
            "trigger_ref": "core.intervaltimer"
        });
        assert!(parse_rule_lifecycle_payload(&payload).is_none());
    }

    #[test]
    fn test_reconnect_backoff_doubles_and_caps_for_unhealthy_sessions() {
        let mut backoff = INITIAL_RECONNECT_BACKOFF;

        for _ in 0..10 {
            backoff = next_reconnect_backoff(backoff, false);
        }

        assert_eq!(backoff, MAX_RECONNECT_BACKOFF);
    }

    #[test]
    fn test_reconnect_backoff_resets_after_healthy_session() {
        let current_backoff = Duration::from_secs(16);

        assert_eq!(
            reconnect_delay_for_session(current_backoff, true),
            INITIAL_RECONNECT_BACKOFF
        );
        assert_eq!(
            next_reconnect_backoff(current_backoff, true),
            INITIAL_RECONNECT_BACKOFF
        );
    }

    #[test]
    fn test_failed_session_does_not_reset_backoff_even_if_long() {
        let session_duration = HEALTHY_SESSION_RESET_THRESHOLD + Duration::from_secs(5);
        let failed_result = Err(anyhow::anyhow!("connection dropped"));
        let current_backoff = Duration::from_secs(8);
        let healthy = is_healthy_session(&failed_result, session_duration);

        assert!(!healthy);
        assert_eq!(
            reconnect_delay_for_session(current_backoff, healthy),
            current_backoff
        );
        assert_eq!(
            next_reconnect_backoff(current_backoff, healthy),
            Duration::from_secs(16)
        );
    }
}
