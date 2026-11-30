use super::*;
use anyhow::{bail, ensure};
use attune_common::{
    auth::jwt::{generate_access_token, JwtConfig},
    models::{
        ActionReferenceVisibility, WorkQueueBatchMode, WorkQueueItemStatus, WorkQueueUpdateStrategy,
    },
    repositories::{
        identity::{
            CreateIdentityInput, CreatePermissionAssignmentInput, CreatePermissionSetInput,
            IdentityRepository, PermissionAssignmentRepository, PermissionSetRepository,
        },
        schema_type::SchemaTypeRepository,
        work_queue::{
            CreateWorkQueueInput, CreateWorkQueueItemInput, WorkQueueItemRepository,
            WorkQueueRepository,
        },
        Create, Delete,
    },
    test_database::TestDatabase,
};
use futures::{future::try_join_all, SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::{sleep, timeout, Instant},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

const SOCKETS: usize = 4;
const SETUP_DEADLINE: Duration = Duration::from_secs(15);
const DELIVER_DEADLINE: Duration = Duration::from_secs(4);
const NOTIFICATION_TYPE: &str = "work_queue_item_updated";

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn seed_private_queue_item(db: &TestDatabase, jwt: &JwtConfig) -> Result<(String, i64, i64)> {
    let identity = IdentityRepository::create(
        db.pool(),
        CreateIdentityInput {
            login: "notifier-delivery".into(),
            display_name: None,
            password_hash: None,
            attributes: json!({"team": "dispatch"}),
        },
    )
    .await?;
    let queue = WorkQueueRepository::create(
        db.pool(),
        CreateWorkQueueInput {
            r#ref: "notifier.delivery".into(),
            pack: None,
            pack_ref: None,
            is_adhoc: true,
            label: "Notifier delivery".into(),
            description: None,
            enabled: true,
            accepting_new_items: true,
            dispatch_action: None,
            dispatch_action_ref: "notifier.dispatch".into(),
            default_priority: 0,
            allow_pending_update: false,
            update_strategy: WorkQueueUpdateStrategy::MergePatch,
            batch_mode: WorkQueueBatchMode::Batch,
            item_schema: json!({}),
            action_params: json!({}),
            trace_tag_template: None,
            permission_set_refs: None,
            config: json!({}),
            reference_visibility: ActionReferenceVisibility::Private,
            reference_allowed_pack_refs: vec![],
        },
    )
    .await?;
    let permission_set = PermissionSetRepository::create(
        db.pool(),
        CreatePermissionSetInput {
            r#ref: "notifier.read_queue_items".into(),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: json!([{
                "resource": "queue_items",
                "actions": ["read"],
                "constraints": { "refs": [queue.r#ref], "attributes": {"team": "dispatch"} }
            }]),
        },
    )
    .await?;
    let assignment = PermissionAssignmentRepository::create(
        db.pool(),
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: permission_set.id,
        },
    )
    .await?;
    let item = WorkQueueItemRepository::create(
        db.pool(),
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref,
            item_key: None,
            priority: 0,
            status: WorkQueueItemStatus::Completed,
            payload: json!({}),
            metadata: json!({}),
            trace_tag: None,
            enqueue_source: "test".into(),
            requested_by_identity: None,
            requested_by_execution: None,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
    )
    .await?;
    Ok((
        generate_access_token(identity.id, &identity.login, jwt)?,
        item.id,
        assignment.id,
    ))
}

async fn receive_json(socket: &mut Socket) -> Result<Value> {
    let frame = socket
        .next()
        .await
        .context("socket ended without a frame")??;
    match frame {
        Message::Text(text) => Ok(serde_json::from_str(&text)?),
        other => bail!("expected JSON text frame, received {other:?}"),
    }
}

async fn ping(socket: &mut Socket) -> Result<()> {
    let payload = b"notifier-delivery".to_vec().into();
    socket.send(Message::Ping(payload)).await?;
    let frame = socket
        .next()
        .await
        .context("socket ended without a pong")??;
    ensure!(
        frame == Message::Pong(b"notifier-delivery".to_vec().into()),
        "expected pong, received {frame:?}"
    );
    Ok(())
}

async fn connect_subscribed(
    address: std::net::SocketAddr,
    token: &str,
    item_id: i64,
) -> Result<Socket> {
    let mut request = format!("ws://{address}/ws").into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "attune.v1".parse()?);
    let (mut socket, _) = connect_async(request).await?;
    ensure!(receive_json(&mut socket).await?["type"] == "welcome");
    socket
        .send(Message::Text(
            json!({"type": "subscribe", "filter": format!("entity:work_queue_item:{item_id}")})
                .to_string()
                .into(),
        ))
        .await?;
    // TCP frame order lets a protocol pong acknowledge processing the preceding subscription.
    ping(&mut socket).await?;
    Ok(socket)
}

async fn wait_for_all_delivery_transactions(
    db: &TestDatabase,
    application_name: &str,
    blocker: i32,
) -> Result<()> {
    let mut last_count = 0;
    timeout(SETUP_DEADLINE, async {
        loop {
            last_count = sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pg_stat_activity
                WHERE datname = current_database() AND application_name = $1
                  AND wait_event_type = 'Lock' AND wait_event = 'advisory'
                  AND $2 = ANY(pg_blocking_pids(pid))",
            )
            .bind(application_name)
            .bind(blocker)
            .fetch_one(db.pool())
            .await?;
            if last_count == SOCKETS as i64 {
                return Ok::<_, sqlx::Error>(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| {
        format!("only {last_count} of {SOCKETS} delivery transactions reached the advisory barrier")
    })??;
    Ok(())
}

async fn dispatch_at_advisory_barrier<'a>(
    db: &'a TestDatabase,
    service: &NotifierService,
    notifications: &mut broadcast::Receiver<Notification>,
    payload: &Value,
) -> Result<sqlx::Transaction<'a, sqlx::Postgres>> {
    let working_pool = ConnectionIdentity::for_process("notifier", "working").application_name();
    let mut blocker = db.pool().begin().await?;
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    SchemaTypeRepository::lock_reclamation(&mut blocker).await?;
    let barrier = async {
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(NOTIFICATION_TYPE)
            .bind(payload.to_string())
            .execute(db.pool())
            .await?;
        let notification = timeout(SETUP_DEADLINE, notifications.recv()).await??;
        crate::websocket_server::dispatch_notification(
            &service.subscriber_manager,
            &service.db_pool,
            notification,
        )
        .await;
        wait_for_all_delivery_transactions(db, &working_pool, blocker_pid).await
    }
    .await;
    if let Err(error) = barrier {
        blocker.rollback().await?;
        return Err(error);
    }
    Ok(blocker)
}

#[tokio::test]
async fn four_access_sockets_deliver_with_full_working_pool_and_recheck_revocation() -> Result<()> {
    attune_common::auth::install_crypto_provider();
    let config = Config::load_from_file(&format!(
        "{}/../../config.test.yaml",
        env!("CARGO_MANIFEST_DIR")
    ))?;
    let db = TestDatabase::create(&config.database)
        .await?
        .with_cleanup_on_drop();
    let result = check_four_access_sockets(&db, config).await;
    db.cleanup().await?;
    result
}

async fn check_four_access_sockets(db: &TestDatabase, mut config: Config) -> Result<()> {
    let separator = if db.database_url().contains('?') {
        '&'
    } else {
        '?'
    };
    config.database.url = format!(
        "{}{separator}options=-c%20search_path%3D{}",
        db.database_url(),
        db.schema()
    );
    let jwt = JwtConfig {
        secret: "notifier-access-socket-delivery-test".into(),
        access_token_expiration: 600,
        refresh_token_expiration: 600,
    };
    config.security.jwt_secret = Some(jwt.secret.clone());
    let (token, item_id, assignment_id) = seed_private_queue_item(db, &jwt).await?;

    let tcp_listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = tcp_listener.local_addr()?;
    let service = NotifierService::new(config).await?;
    let mut notifications = service.websocket_server.notification_tx.subscribe();
    let app = service.websocket_server.router();
    let mut tasks = JoinSet::new();
    let stop = service.shutdown.clone();
    tasks.spawn(async move {
        axum::serve(tcp_listener, app)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
            .context("test WebSocket server")
    });
    let pg_listener = service.postgres_listener.clone();
    let stop = service.shutdown.clone();
    let (ready, listening) = oneshot::channel();
    tasks.spawn(async move {
        let mut ready = Some(ready);
        tokio::select! {
            result = pg_listener.listen_with_health(SETUP_DEADLINE, |healthy| {
                if healthy {
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(());
                    }
                }
            }) => result,
            _ = stop.cancelled() => Ok(()),
        }
    });

    let result = async {
        let options = service.db_pool.options();
        ensure!(options.get_max_connections() as usize == SOCKETS);
        ensure!(DELIVER_DEADLINE < options.get_acquire_timeout());
        timeout(SETUP_DEADLINE, listening).await??;
        let sockets = timeout(
            SETUP_DEADLINE,
            try_join_all((0..SOCKETS).map(|_| connect_subscribed(address, &token, item_id))),
        )
        .await
        .context("four socket subscriptions did not become ready")??;
        ensure!(service.subscriber_manager.subscription_count() == SOCKETS);
        let expected_payload = json!({
            "entity_type": "work_queue_item",
            "entity_id": item_id,
            "test_marker": "four-socket-delivery"
        });
        let mut payload = expected_payload.clone();
        payload["trace_tag"] = json!("legacy-publisher-tag");
        dispatch_at_advisory_barrier(db, &service, &mut notifications, &payload)
            .await?
            .rollback()
            .await?;
        let sockets = timeout(
            DELIVER_DEADLINE,
            try_join_all(sockets.into_iter().enumerate().map(|(index, mut socket)| {
                let payload = &expected_payload;
                async move {
                    let frame = receive_json(&mut socket).await?;
                    ensure!(
                        frame["type"] == "notification"
                            && frame["notification_type"] == NOTIFICATION_TYPE
                            && frame["entity_id"] == item_id
                            && frame["payload"] == *payload,
                        "socket {index} received an unexpected frame: {frame}"
                    );
                    Ok::<_, anyhow::Error>(socket)
                }
            })),
        )
        .await
        .context("four deliveries did not complete before the working pool acquire timeout")??;
        let sockets = timeout(
            SETUP_DEADLINE,
            try_join_all(sockets.into_iter().map(|mut socket| async move {
                ping(&mut socket).await?;
                // An invalid filter produces an application reply through the checked writer.
                socket
                    .send(Message::Text(
                        r#"{"type":"subscribe","filter":"invalid"}"#.into(),
                    ))
                    .await?;
                let response = receive_json(&mut socket).await?;
                ensure!(response["type"] == "error", "unexpected reply: {response}");
                Ok::<_, anyhow::Error>(socket)
            })),
        )
        .await
        .context("sockets did not respond after delivery")??;

        let mut revoked_payload = payload;
        revoked_payload["test_marker"] = json!("four-socket-revocation");
        // Measure from before any writer can start its five-second statement
        // timeout, through acknowledged release of the graph blocker.
        let revocation_started = Instant::now();
        timeout(DELIVER_DEADLINE, async {
            let blocker =
                dispatch_at_advisory_barrier(db, &service, &mut notifications, &revoked_payload)
                    .await?;
            let removed = PermissionAssignmentRepository::delete(db.pool(), assignment_id).await;
            blocker.rollback().await?;
            ensure!(removed?, "assignment disappeared before revocation");
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("revocation must release the graph barrier before any writer can time out")??;
        ensure!(
            revocation_started.elapsed() < DELIVER_DEADLINE,
            "revocation exceeded the graph barrier deadline"
        );
        timeout(
            DELIVER_DEADLINE,
            try_join_all(
                sockets
                    .into_iter()
                    .enumerate()
                    .map(|(index, mut socket)| async move {
                        let frame = socket
                            .next()
                            .await
                            .context("revoked socket ended without a close frame")??;
                        match frame {
                            Message::Close(Some(close)) if u16::from(close.code) == 4401 => Ok(()),
                            other => {
                                bail!("revoked socket {index} received unexpected frame: {other:?}")
                            }
                        }
                    }),
            ),
        )
        .await
        .context("revoked sockets did not close after the barrier")??;
        Ok(())
    }
    .await;

    // The upgrade tasks own their sockets separately from the HTTP server task.
    let clients_gone = timeout(SETUP_DEADLINE, async {
        while service.subscriber_manager.client_count() != 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    service.request_shutdown();
    let stopped = timeout(SETUP_DEADLINE, async {
        while let Some(result) = tasks.join_next().await {
            result??;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    tasks.shutdown().await;
    let drained = service.shutdown().await;
    stopped.context("test notifier tasks did not stop")??;
    drained?;
    clients_gone.context("test WebSocket handlers did not unregister")?;
    result
}
