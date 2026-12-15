#!/usr/bin/env python3
"""Configure offline recorded admission. Requires psycopg 3 and verified PostgreSQL TLS."""
import argparse
import ctypes
import json
import os
from pathlib import Path
import stat
import sys
from urllib.parse import parse_qsl, unquote, urlsplit
from uuid import UUID


def private_json(path, limit):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    try:
        before = os.fstat(fd)
        if not (stat.S_ISREG(before.st_mode) and stat.S_IMODE(before.st_mode) == 0o600
                and before.st_uid == os.geteuid() and before.st_nlink == 1 and before.st_size <= limit):
            raise ValueError('private input')
        with os.fdopen(fd, "rb", closefd=False) as stream:
            data = stream.read(limit + 1)
        after = os.fstat(fd)
        named = os.stat(path, follow_symlinks=False)
        if len(data) > limit or any(getattr(before, k) != getattr(after, k) for k in ("st_dev","st_ino","st_mode","st_uid","st_nlink","st_size","st_mtime_ns","st_ctime_ns")) or named.st_ino != before.st_ino or named.st_dev != before.st_dev:
            raise ValueError('changed input')
        return json.loads(data)
    finally:
        os.close(fd)


class RedactedParser(argparse.ArgumentParser):
    def error(self, message):
        raise ValueError("invalid arguments")


def database_url(value):
    url = urlsplit(value)
    if (url.scheme not in ('postgres', 'postgresql') or url.netloc.count('@') != 1
            or not url.username or not url.password or not url.hostname
            or not url.path.strip('/') or url.fragment):
        raise ValueError('explicit connection required')
    host = unquote(url.hostname)
    if host.startswith(('/', '@')) or ',' in host:
        raise ValueError('one TCP host required')
    pairs = parse_qsl(url.query, keep_blank_values=True, strict_parsing=True)
    options = dict(pairs)
    if (len(options) != len(pairs) or options.get('sslmode') != 'verify-full'
            or any(key not in ('sslmode', 'sslrootcert') or not val
                   for key, val in pairs)):
        raise ValueError('verified TLS required')
    return value


def verify_ledger(cur, root, schema):
    """Compare the authoritative runner's exact history to this checkout."""
    from hashlib import sha384
    from psycopg import sql

    cur.execute("""
        SELECT n.nspname, c.relname, c.relkind = 'r' AND
            c.relowner = (SELECT nspowner FROM pg_namespace WHERE nspname = %s)
            AND NOT c.relrowsecurity AND NOT c.relforcerowsecurity
        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname IN (%s, 'public')
            AND c.relname IN ('_sqlx_migrations', '_migrations', '_attune_migration_runner')
        ORDER BY n.nspname, c.relname
    """, (schema, schema))
    records = {(ns, table): trusted for ns, table, trusted in cur.fetchall()}
    marker = ('public', '_attune_migration_runner')
    has_marker = marker in records
    histories = {key for key in records if key != marker}
    if len(histories) != 1 or not all(records.values()):
        raise ValueError('one trusted runner history required')
    (namespace, history), = histories
    if namespace != schema:
        raise ValueError('history must be in installation schema')
    files = sorted((root / 'migrations').glob('*.sql'))
    if history == '_migrations':
        if not has_marker:
            raise ValueError('Docker runner claim required')
        cur.execute("SELECT runner, legacy_checksum_adoption FROM public._attune_migration_runner WHERE id = 1")
        if cur.fetchone() != ('docker', False):
            raise ValueError('Docker runner claim or checksum adoption conflict')
        query = sql.SQL('SELECT filename, checksum_sha384 FROM {}._migrations ORDER BY filename')
        expected = [(p.name, sha384(p.read_bytes()).hexdigest()) for p in files]
    else:
        if has_marker:
            cur.execute("SELECT runner FROM public._attune_migration_runner WHERE id = 1")
            if cur.fetchone() != ('sqlx',):
                raise ValueError('SQLx runner claim conflict')
        query = sql.SQL('SELECT version, checksum, success FROM {}._sqlx_migrations ORDER BY version')
        expected = [(int(p.name.split('_')[0]), sha384(p.read_bytes()).digest(), True) for p in files]
    cur.execute(query.format(sql.Identifier(schema)))
    if cur.fetchall() != expected:
        raise ValueError('frozen migration ledger differs')


def transfer_installation(cur, root, inventory):
    from psycopg import sql

    schema = sql.Identifier(inventory['schema'])
    cur.execute((root / 'deployment/rollout-admin/transfer-installation-ownership.sql').read_text())
    cur.execute(sql.SQL('SET LOCAL ROLE {}').format(sql.Identifier(inventory['owner']['name'])))
    cur.execute(sql.SQL('SET LOCAL search_path TO {}, pg_temp').format(schema))
    cur.execute((root / 'deployment/rollout-admin/consumer-observations.candidate.sql').read_text())
    if 'cache_owner' in inventory:
        cur.execute((root / 'deployment/rollout-admin/cache-partition-creation.candidate.sql').read_text())
    cur.execute('RESET ROLE')
    cur.execute('SET LOCAL search_path TO pg_catalog, pg_temp')


def assume_managed_owner(cur, inventory):
    """Allow the inventoried offline migrator to use its one SET-only grant."""
    from psycopg import sql

    migrator, owner = inventory['migrator'], inventory['owner']
    cur.execute("""
        SELECT NOT actor.rolsuper AND NOT actor.rolcreaterole AND NOT actor.rolcreatedb
          AND NOT actor.rolreplication AND NOT actor.rolbypassrls AND actor.rolcanlogin
          AND NOT owner.rolcanlogin AND NOT owner.rolsuper AND NOT owner.rolcreaterole
          AND NOT owner.rolcreatedb AND NOT owner.rolreplication AND NOT owner.rolbypassrls
          AND (SELECT count(*) FROM pg_auth_members WHERE member = actor.oid) = 1
          AND n.nspowner = owner.oid
          AND EXISTS (SELECT 1 FROM pg_database WHERE datname = current_database() AND datdba = owner.oid)
        FROM pg_roles actor
        JOIN pg_auth_members m ON m.member = actor.oid
        JOIN pg_roles owner ON owner.oid = m.roleid
        JOIN pg_namespace n ON n.nspname = %s
        WHERE actor.rolname = session_user AND actor.rolname = %s AND actor.oid = %s::oid
          AND owner.rolname = %s AND owner.oid = %s::oid
          AND m.set_option AND NOT m.inherit_option AND NOT m.admin_option
    """, (inventory['schema'], migrator['name'], migrator['oid'], owner['name'], owner['oid']))
    if cur.fetchone() != (True,):
        raise ValueError('inventoried managed PostgreSQL migrator required')
    cur.execute(sql.SQL('SET LOCAL ROLE {}').format(sql.Identifier(owner['name'])))


def verify_managed_role_custody(cur, inventory, creator):
    """Require the documented PostgreSQL 16 ADMIN-only creator posture."""
    owner = inventory['owner']
    migrator = inventory['migrator']
    cache_owner = inventory['cache_owner']
    operator = inventory['operator']
    capability = inventory['capability']
    cur.execute("""
        SELECT
          (SELECT count(*) = 2 AND bool_and(
              (member = %s::oid AND admin_option AND NOT inherit_option AND NOT set_option)
              OR (member = %s::oid AND NOT admin_option AND NOT inherit_option AND set_option))
           FROM pg_auth_members WHERE roleid = %s::oid),
          (SELECT count(*) = 1 AND bool_and(
              member = %s::oid AND admin_option AND NOT inherit_option AND NOT set_option)
           FROM pg_auth_members WHERE roleid = %s::oid),
          (SELECT count(*) = 1 AND bool_and(
              member = %s::oid AND admin_option AND NOT inherit_option AND NOT set_option)
           FROM pg_auth_members WHERE roleid = %s::oid),
          (SELECT count(*) = 1 AND bool_and(
              member = %s::oid AND admin_option AND NOT inherit_option AND NOT set_option)
           FROM pg_auth_members WHERE roleid = %s::oid),
          (SELECT count(*) = 2 AND bool_and(
              (member = %s::oid AND admin_option AND NOT inherit_option AND NOT set_option)
              OR (member = %s::oid AND NOT admin_option AND NOT inherit_option AND NOT set_option))
           FROM pg_auth_members WHERE roleid = %s::oid),
          NOT EXISTS (
              SELECT 1 FROM jsonb_array_elements(%s::jsonb) runtime
              WHERE (SELECT count(*) = 1 AND bool_and(
                         member = %s::oid AND admin_option
                         AND NOT inherit_option AND NOT set_option)
                     FROM pg_auth_members
                     WHERE roleid = (runtime->>'oid')::oid) IS NOT TRUE)
    """, (creator['oid'], migrator['oid'], owner['oid'],
          creator['oid'], migrator['oid'],
          creator['oid'], cache_owner['oid'],
          creator['oid'], operator['oid'],
          creator['oid'], operator['oid'], capability['oid'],
          json.dumps(inventory['runtimes']), creator['oid']))
    if cur.fetchone() != (True, True, True, True, True, True):
        raise ValueError('managed role custody or createrole_self_grant conflict')


def configure_managed(cur, root, inventory):
    from psycopg import sql

    if inventory['operation'] != 'configure' or inventory.get('cache_runtime_profile'):
        raise ValueError('managed bootstrap requires the initial recorded profile')
    inventory = inventory.copy()
    supervisor = inventory.pop('supervisor')
    readiness = inventory.pop('readiness')
    if readiness not in inventory['runtimes']:
        raise ValueError('readiness login must be inventoried')
    creator = inventory.pop('role_creator')
    if set(creator) != {'name', 'oid'}:
        raise ValueError('role creator must be inventoried')
    cur.execute("""
        SELECT 1 FROM pg_roles
        WHERE rolname = %s AND oid = %s::oid AND rolcanlogin AND rolcreaterole AND NOT rolsuper
          AND oid NOT IN (%s::oid, %s::oid)
    """, (creator['name'], creator['oid'], inventory['owner']['oid'], inventory['migrator']['oid']))
    if cur.fetchone() != (1,):
        raise ValueError('exact non-superuser role creator required')
    verify_managed_role_custody(cur, inventory, creator)
    cur.execute("""
        SELECT EXISTS (
            SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = %s AND CASE WHEN c.relkind = 'S'
                THEN has_sequence_privilege(%s::oid, c.oid, 'USAGE,SELECT,UPDATE')
                WHEN c.relkind IN ('r','p','v','m','f')
                THEN has_table_privilege(%s::oid, c.oid, 'DELETE,TRUNCATE,TRIGGER')
                  OR has_any_column_privilege(%s::oid, c.oid, 'SELECT,INSERT,UPDATE,REFERENCES')
                ELSE false END
        )
    """, (inventory['schema'], readiness['oid'], readiness['oid'], readiness['oid']))
    if cur.fetchone() != (False,):
        raise ValueError('readiness login must not have application data access')
    capability, operator = inventory['capability'], inventory['operator']
    cur.execute("""
        SELECT 1 FROM pg_auth_members WHERE roleid = %s::oid AND member = %s::oid
          AND NOT admin_option AND NOT inherit_option AND NOT set_option
    """, (capability['oid'], operator['oid']))
    if cur.fetchone() != (1,):
        raise ValueError('preprovisioned operator capability required')

    schema = sql.Identifier(inventory['schema'])
    cur.execute(sql.SQL('SET LOCAL search_path TO {}, pg_temp').format(schema))
    cur.execute((root / 'deployment/rollout-admin/consumer-observations.candidate.sql').read_text())
    cur.execute("""
        INSERT INTO recorded_consumer_managed_roles (creator_oid, creator_name, readiness_oid)
        VALUES (%s::oid, %s::name, %s::oid)
    """, (creator['oid'], creator['name'], readiness['oid']))
    cur.execute('SET LOCAL search_path TO pg_catalog, pg_temp')
    cur.execute('CREATE TEMP TABLE rollout_provision_input(document JSONB) ON COMMIT DROP')
    cur.execute('INSERT INTO rollout_provision_input VALUES (%s::jsonb)', (json.dumps(inventory),))
    cur.execute((root / 'deployment/rollout-admin/provision.sql').read_text())

    reader = sql.Identifier(readiness['name'])
    cur.execute(sql.SQL('GRANT CONNECT ON DATABASE {} TO {}').format(
        sql.Identifier(cur.connection.info.dbname), reader))
    cur.execute(sql.SQL('GRANT USAGE ON SCHEMA {} TO {}').format(schema, reader))
    cur.execute(sql.SQL('GRANT EXECUTE ON FUNCTION {}.current_recorded_consumer_evidence(uuid) TO {}').format(
        schema, reader))
    install_native_maintenance(cur, root, inventory, supervisor, creator, readiness)


def install_native_maintenance(cur, root, inventory, supervisor, creator, readiness):
    """Install the two partition DDL entrypoints for an exact non-reporting login."""
    from psycopg import sql

    if set(supervisor) != {'name', 'oid'} or supervisor not in inventory['runtimes'] or supervisor == readiness:
        raise ValueError('a distinct inventoried supervisor login is required')
    schema = sql.Identifier(inventory['schema'])
    cur.execute(sql.SQL('SET LOCAL search_path TO {}, pg_temp').format(schema))
    cur.execute("""
        SELECT EXISTS (
            SELECT 1 FROM recorded_consumer_managed_roles
            WHERE creator_oid = %s::oid AND creator_name = %s::name AND readiness_oid = %s::oid
        )
    """, (creator['oid'], creator['name'], readiness['oid']))
    if cur.fetchone() != (True,):
        raise ValueError('managed role identities do not match this installation')

    def verify_supervisor():
        cur.execute("""
            SELECT recorded_consumer_isolated_login(role.oid)
                AND NOT has_schema_privilege(role.oid, current_schema(), 'CREATE')
                AND NOT has_database_privilege(role.oid, current_database(), 'CREATE')
                AND NOT has_function_privilege(role.oid,
                    'report_recorded_consumer(jsonb,uuid,uuid,uuid,integer,bigint,boolean)', 'EXECUTE')
                AND NOT EXISTS (
                    SELECT 1 FROM recorded_consumer_binding
                    WHERE reporter_oid = role.oid OR reporter = role.rolname
                )
            FROM pg_roles role
            WHERE role.rolname = %s AND role.oid = %s::oid AND role.rolcanlogin
                AND NOT role.rolsuper AND NOT role.rolcreaterole AND NOT role.rolcreatedb
                AND NOT role.rolreplication AND NOT role.rolbypassrls
        """, (supervisor['name'], supervisor['oid']))
        if cur.fetchone() != (True,):
            raise ValueError('conflicting supervisor login')

    verify_supervisor()
    cur.execute((root / 'deployment/rollout-admin/native-maintenance.sql').read_text())
    cur.execute(sql.SQL("""
        GRANT EXECUTE ON FUNCTION
            native_partition_ensure_day(native_partition_parent,timestamptz,bigint),
            native_partition_expire(native_partition_parent,bigint,timestamptz)
        TO {}
    """).format(sql.Identifier(supervisor['name'])))
    # GRANT addresses the role by name. Check that its inventoried identity still matches.
    verify_supervisor()


def bind_managed(cur, inventory, bindings):
    """Bind the entire staged cohort before the operator activates its receipt."""
    from psycopg import sql

    if set(bindings) != {'generation', 'reporters'}:
        raise ValueError('invalid binding inventory')
    generation = UUID(bindings['generation'])
    schema = sql.Identifier(inventory['schema'])
    cur.execute(sql.SQL('SET LOCAL search_path TO {}, pg_temp').format(schema))
    cur.execute('SELECT generation FROM recorded_rollout_active WHERE singleton FOR UPDATE')
    active, = cur.fetchone()
    cur.execute("""
        SELECT g.id, g.expected FROM recorded_rollout_generation g
        WHERE g.generation = %s AND NOT EXISTS (
            SELECT 1 FROM recorded_consumer_observation o WHERE o.rollout = g.id
        )
    """, (generation,))
    target = cur.fetchone()
    if target is None or target[0] == active:
        raise ValueError('binding requires a staged inactive generation')
    rollout_id, expected = target
    members = {(UUID(member['instance']), UUID(member['boot'])): member['role']
               for member in expected['members']}
    reporters = bindings['reporters']
    if len(reporters) != len(members):
        raise ValueError('the entire recorded cohort must be bound')
    for reporter in reporters:
        if set(reporter) != {'instance', 'boot', 'login'} or set(reporter['login']) != {'name', 'oid'}:
            raise ValueError('invalid reporter inventory')
        instance, boot = UUID(reporter['instance']), UUID(reporter['boot'])
        role = members.pop((instance, boot))
        login = reporter['login']
        cur.execute("""
            SELECT NOT has_schema_privilege(role.oid, %s, 'CREATE')
                   AND NOT has_database_privilege(role.oid, current_database(), 'CREATE')
                   AND NOT EXISTS (
                       SELECT 1 FROM pg_class c
                       JOIN pg_namespace n ON n.oid = c.relnamespace
                       WHERE n.nspname = %s AND c.relkind = 'r'
                         AND (starts_with(c.relname, 'recorded_rollout_') OR starts_with(c.relname, 'recorded_consumer_')
                              OR c.relname IN ('_sqlx_migrations', '_migrations'))
                         AND (has_table_privilege(role.oid, c.oid, 'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')
                              OR has_any_column_privilege(role.oid, c.oid, 'INSERT,UPDATE,REFERENCES')
                              OR (c.relname IN ('recorded_rollout_offline_receipt', 'recorded_rollout_receipt_terminal')
                                  AND has_any_column_privilege(role.oid, c.oid, 'SELECT')))
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM pg_proc p
                       JOIN pg_namespace n ON n.oid = p.pronamespace
                       WHERE n.nspname = %s
                       AND (p.proname IN ('stage_recorded_rollout', 'activate_recorded_rollout',
                                         'issue_recorded_rollout_receipt', 'consume_recorded_rollout_receipt',
                                         'revoke_recorded_rollout_receipt', 'recorded_rollout_admin_ledger')
                            OR (p.prosecdef AND p.proname IN ('native_partition_ensure_day', 'native_partition_expire')))
                         AND has_function_privilege(role.oid, p.oid, 'EXECUTE')
                   )
            FROM pg_roles role WHERE role.rolname = %s AND role.oid = %s::oid
        """, (inventory['schema'], inventory['schema'], inventory['schema'], login['name'], login['oid']))
        if cur.fetchone() != (True,):
            raise ValueError('conflicting reporter login')
        cur.execute('SELECT bind_recorded_consumer(%s, %s, %s, %s::name, %s::oid)',
                    (generation, instance, boot, login['name'], login['oid']))
        ident = sql.Identifier(login['name'])
        cur.execute(sql.SQL('GRANT CONNECT ON DATABASE {} TO {}').format(
            sql.Identifier(cur.connection.info.dbname), ident))
        cur.execute(sql.SQL('GRANT USAGE ON SCHEMA {} TO {}').format(schema, ident))
        cur.execute(sql.SQL('GRANT EXECUTE ON FUNCTION report_recorded_consumer(jsonb,uuid,uuid,uuid,integer,bigint,boolean) TO {}').format(ident))
        if role in ('api', 'executor'):
            cur.execute(sql.SQL('GRANT EXECUTE ON FUNCTION current_recorded_consumer_evidence(uuid) TO {}').format(ident))

    # GRANT takes role names. Recheck the bound OIDs and their authority
    # together before committing any of the roster or grants.
    cur.execute("""
        SELECT count(*) FROM recorded_consumer_binding b
        JOIN pg_roles role ON role.oid = b.reporter_oid AND role.rolname = b.reporter
        WHERE b.rollout = %s AND recorded_consumer_isolated_login(role.oid)
          AND has_database_privilege(role.oid, current_database(), 'CONNECT')
          AND has_schema_privilege(role.oid, %s, 'USAGE')
          AND has_function_privilege(
              role.oid, 'report_recorded_consumer(jsonb,uuid,uuid,uuid,integer,bigint,boolean)', 'EXECUTE'
          )
          AND (b.role NOT IN ('api', 'executor')
               OR has_function_privilege(role.oid, 'current_recorded_consumer_evidence(uuid)', 'EXECUTE'))
    """, (rollout_id, inventory['schema']))
    if cur.fetchone() != (len(reporters),):
        raise ValueError('reporter identity or grants changed during binding')


def main():
    if sys.platform != 'linux' or ctypes.CDLL(None).prctl(4, 0, 0, 0, 0) != 0:
        raise ValueError('parent protection')
    os.umask(0o077)
    os.environ.clear()
    parser = RedactedParser(description=__doc__)
    parser.add_argument('--credentials', '--dba-credentials', dest='dba_credentials', required=True)
    parser.add_argument('--inventory', required=True)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--transfer-installation-ownership', action='store_true',
                      help='One-shot ownership cutover and install the candidate observation transport')
    mode.add_argument('--cache-runtime-profile', action='store_true', help='Explicit cache role supplement; never creates/adopts roles or converts history')
    mode.add_argument('--managed-postgresql', action='store_true',
                      help='Install the recorded profile via the inventoried offline migrator')
    mode.add_argument('--managed-native-maintenance', action='store_true',
                      help='Install native maintenance on a previously bootstrapped managed database')
    mode.add_argument('--bind-recorded-consumers', metavar='BINDINGS',
                      help='Bind a complete staged cohort via the inventoried offline migrator')
    args = parser.parse_args()
    credential = private_json(args.dba_credentials, 16384)
    inventory = private_json(args.inventory, 65536)
    if set(credential) != {'database_url'}:
        raise ValueError('credential shape')
    url = database_url(credential['database_url'])
    managed = args.managed_postgresql or args.managed_native_maintenance or args.bind_recorded_consumers
    if managed:
        ca = dict(parse_qsl(urlsplit(url).query)).get('sslrootcert', '')
        if not Path(ca).is_absolute():
            raise ValueError('managed PostgreSQL requires an explicit absolute CA path')
    import psycopg
    # libpq can prefer GSS encryption over TLS unless explicitly disabled.
    with psycopg.connect(url, connect_timeout=10, gssencmode='disable',
                          application_name='attune-offline-dba', options='-c search_path=pg_catalog,pg_temp -c statement_timeout=15000 -c lock_timeout=10000 -c idle_in_transaction_session_timeout=20000') as conn:
        with conn.cursor() as cur:
            if managed:
                assume_managed_owner(cur, inventory)
            else:
                cur.execute('SELECT current_user=session_user AND rolsuper FROM pg_catalog.pg_roles WHERE rolname=session_user')
                if cur.fetchone() != (True,):
                    raise ValueError('explicit DBA session required')
            root = Path(__file__).resolve().parents[1]
            cur.execute('SELECT pg_advisory_xact_lock(78210015)')
            verify_ledger(cur, root, inventory['schema'])
            if managed:
                from psycopg import sql

                cur.execute(sql.SQL("SELECT {}.recorded_rollout_installation()->>'uuid'").format(
                    sql.Identifier(inventory['schema'])))
                if cur.fetchone() != (inventory['installation'],):
                    raise ValueError('the managed PostgreSQL installation UUID does not match')
            if args.managed_postgresql:
                configure_managed(cur, root, inventory)
            elif args.managed_native_maintenance:
                verify_managed_role_custody(cur, inventory, inventory['role_creator'])
                install_native_maintenance(cur, root, inventory, inventory['supervisor'],
                                           inventory['role_creator'], inventory['readiness'])
            elif args.bind_recorded_consumers:
                bind_managed(cur, inventory, private_json(args.bind_recorded_consumers, 1048576))
            else:
                provision_as_dba(cur, root, inventory, args)
    print('{"configured":true}')


def provision_as_dba(cur, root, inventory, args):
    input_table = 'cache_runtime_provision_input' if args.cache_runtime_profile else 'rollout_provision_input'
    cur.execute('CREATE TEMP TABLE ' + input_table + '(document JSONB) ON COMMIT DROP')
    cur.execute('INSERT INTO ' + input_table + ' VALUES (%s::jsonb)', (json.dumps(inventory),))
    if args.transfer_installation_ownership:
        transfer_installation(cur, root, inventory)
        verify_ledger(cur, root, inventory['schema'])
    else:
        asset = 'cache-runtime-profile.sql' if args.cache_runtime_profile else 'provision.sql'
        cur.execute((root / 'deployment/rollout-admin' / asset).read_text())


if __name__ == '__main__':
    try:
        main()
    except Exception:
        print('{"error":"provisioning_denied_or_commit_unknown"}', file=sys.stderr)
        sys.exit(1)
