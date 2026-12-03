-- A shutdown can cancel an admission before the original request arrives.
CREATE TABLE manager_sensor_start_cancellation (
    manager_session BIGINT NOT NULL REFERENCES manager_session(id) ON DELETE CASCADE,
    request UUID NOT NULL,
    PRIMARY KEY (manager_session, request)
);
