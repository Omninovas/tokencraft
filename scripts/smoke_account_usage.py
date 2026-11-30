"""Verify API key attribution and both reporting scopes with disposable PostgreSQL."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from secrets import token_hex
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import urlencode, urlsplit

from postgres_tools import hold_database_locks, postgres_bin

from smoke_workflow_contract import (
    assert_private_response, backpressure_api, call, command, loopback_port, provision, ready, rehearse, service,
)


SCOPES = ["requests:submit", "requests:read", "usage:read"]


def bearer(issued):
    return {"Authorization": f"Bearer {issued['token']}"}


def rows_by_id(page):
    return {row["id"]: row for row in page["rows"]}


def project_fixture_database(directory, settings):
    db = urlsplit(settings["DATABASE_URL"])
    env = dict(settings, PGHOST=db.hostname, PGPORT=str(db.port), PGUSER=db.username,
               PGPASSWORD=db.password, PGDATABASE=db.path.removeprefix("/"))
    psql = (postgres_bin() / "psql", "-XqwAt", "-v", "ON_ERROR_STOP=1")

    def sql(statement, **bindings):
        args = [part for name, value in bindings.items() for part in ("-v", f"{name}={value}")]
        return command(*psql, *args, "-f", "-", cwd=directory, env=env, stdin=statement + ";\n")

    def lock(statement, *, commit=False, **bindings):
        args = [part for name, value in bindings.items() for part in ("-v", f"{name}={value}")]
        return hold_database_locks((*psql, *args), directory, env, statement, commit=commit)

    def waiting(marker, *, minimum=1):
        deadline = monotonic() + 5
        while int(sql("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' "
                      "AND query LIKE '%' || :'marker' || '%'", marker=marker)) < minimum:
            if monotonic() >= deadline:
                raise AssertionError(f"Project operation did not wait on {marker}")
            sleep(0.04)

    return sql, lock, waiting


def verify_scoped_request_reads(port, reader, visible, other):
    auth = bearer(reader)
    request = f"/v1/requests/{visible}"
    outside = f"/v1/requests/{other}"
    for route in (request, f"/v1/model-requests/{visible}"):
        status, headers = call(port, route, 200, headers=auth)
        assert status["id"] == visible
        assert_private_response(headers)
        unchanged, conditional = call(port, route, 304, headers={**auth, "If-None-Match": headers["ETag"]})
        assert unchanged == b"" and conditional["ETag"] == headers["ETag"]
        assert_private_response(conditional)
        _, denied = call(port, route.replace(visible, other), 404, headers=auth)
        assert_private_response(denied)

    for suffix in ("/events", "/trace", "/trace/otlp", "/trace/baseline"):
        result, headers = call(port, request + suffix, 200, headers=auth)
        assert_private_response(headers)
        _, denied = call(port, outside + suffix, 404, headers=auth)
        assert_private_response(denied)
        if suffix == "/events":
            assert result["id"] == visible and result["events"]
        elif suffix == "/trace":
            assert result["evidence"]["request_id"] == visible
            assert result["observed_at"] == headers["TokenCraft-Trace-Observed-At"]
            tag = headers["ETag"]
            conditional_auth = {**auth, "If-None-Match": tag}
            unchanged, conditional = call(port, request + suffix, 304, headers=conditional_auth)
            assert unchanged == b"" and conditional["ETag"] == tag
            assert conditional["TokenCraft-Trace-Observed-At"]
            assert_private_response(conditional)
            _, denied = call(port, outside + suffix, 404, headers=conditional_auth)
            assert denied["ETag"] is None
            assert_private_response(denied)
        elif suffix == "/trace/otlp":
            assert result["resourceSpans"] and visible in str(result)
        else:
            assert result["timings"] and other not in result["request_ids"]
    print("PASS scoped request reads preserve conditional polling, event timelines, traces, and export isolation")


def verify_project_credential_authority(port, peer, owner, account, directory, settings):
    sql, lock, waiting = project_fixture_database(directory, settings)
    scope = "?" + urlencode({"account_id": account})
    project, _ = call(port, "/v1/projects" + scope, 201, method="POST", headers=owner,
                      body={"name": "Project credential authority fixture"})
    base = f"/v1/projects/{project['id']}"
    principals = base + "/service-principals"
    metadata = base + "/credentials" + scope
    attach = base + "/credentials/attached" + scope
    issue = {"name": "Attached fixture", "scopes": ["requests:read"], "attach": True}
    attached, _ = call(port, principals + scope, 201, method="POST", headers=owner, body=issue)
    reserve, _ = call(port, principals + scope, 201, method="POST", headers=owner,
                      body={**issue, "name": "Unattached fixture", "attach": False})
    attachment = {"principal_id": reserve["principal_id"]}
    principal = principals + f"/{reserve['principal_id']}"
    key = base + f"/keys/{reserve['id']}" + scope

    def project_lock():
        return lock("SELECT id FROM gateway_projects WHERE id = :'id' FOR UPDATE\n\\gset", id=project["id"])

    def state():
        rows, _ = call(port, metadata, 200, headers=owner)
        audits = sql("SELECT count(*) FROM account_audit_logs WHERE account_id = :'id' "
                     "AND target_type IN ('gateway_project_key', 'gateway_service_principal')", id=account)
        return rows, audits

    def blocked(auth, method, path, body, status, code, held, marker, change):
        before = state()
        with ThreadPoolExecutor(max_workers=1) as tasks:
            with held:
                response = tasks.submit(call, port, path, status, method=method, body=body, headers=auth, timeout=15)
                waiting(marker)
                change()
            denied, headers = response.result(timeout=8)
        assert_private_response(headers)
        assert denied["error"]["code"] == code and "token" not in denied and "keys" not in denied
        assert state() == before

    login = {"email": f"project-keys-{token_hex(8)}@example.test", "password": token_hex(24)}
    invited, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                      body={"email": login["email"], "role": "admin"})
    signed_up, _ = call(port, "/v1/auth/signup", 201, method="POST",
                        body={**login, "invitation": invited["code"]})
    admin_id = signed_up["user"]["id"]

    def login_admin():
        _, headers = call(peer, "/v1/auth/login", 200, method="POST", body=login)
        return {"Cookie": headers["Set-Cookie"].split(";", 1)[0]}

    project_marker = "SELECT attached_principal_id FROM gateway_projects WHERE"
    principal_query = "SELECT id FROM gateway_service_principals WHERE id = :'id' FOR UPDATE\n\\gset"
    key_query = "SELECT id FROM gateway_project_keys WHERE id = :'id' FOR UPDATE\n\\gset"
    for method, path, body, held, marker in (
        ("POST", principals + scope, issue, project_lock(), project_marker),
        ("PUT", attach, attachment, project_lock(), project_marker),
        ("POST", principal + "/keys" + scope, {}, lock(principal_query, id=reserve["principal_id"]),
         "INSERT INTO gateway_project_keys"),
        ("DELETE", key, None, lock(key_query, id=reserve["id"]), "UPDATE gateway_project_keys SET revoked_at"),
    ):
        acting = login_admin()
        blocked(acting, method, path, body, 401, "unauthorized", held, marker,
                lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=acting))

    def set_role(role):
        sql("UPDATE account_members SET role = :'role' WHERE account_id = :'account' AND user_id = :'user'",
            role=role, account=account, user=admin_id)

    acting = login_admin()
    blocked(acting, "DELETE", principal + scope, None, 403, "forbidden",
            lock(principal_query, id=reserve["principal_id"]), "UPDATE gateway_service_principals SET revoked_at",
            lambda: set_role("member"))
    set_role("admin")
    blocked(acting, "GET", metadata, None, 404, "not_found",
            lock("LOCK TABLE gateway_project_keys IN ACCESS EXCLUSIVE MODE;"),
            "FROM gateway_project_keys WHERE account_id",
            lambda: call(peer, f"/v1/accounts/{account}/members/{admin_id}", 200, method="DELETE", headers=owner))
    print("PASS project credential writes and metadata respected current administrator access under contention")

    def wait_for_expiry():
        assert sql("SELECT EXISTS (SELECT 1 FROM pg_stat_activity "
                   "WHERE wait_event_type = 'Lock' AND query LIKE '%' || :'marker' || '%' "
                   "AND xact_start < (SELECT expires_at FROM gateway_project_keys WHERE id = :'key'))",
                   marker=project_marker, key=reserve["id"]) == "t"
        sql("SELECT pg_sleep(greatest(0, extract(epoch FROM expires_at - clock_timestamp()) + 0.05)) "
            "FROM gateway_project_keys WHERE id = :'key'", key=reserve["id"])

    sql("UPDATE gateway_project_keys SET expires_at = clock_timestamp() + interval '4 seconds' "
        "WHERE id = :'key'", key=reserve["id"])
    blocked(owner, "PUT", attach, attachment, 404, "not_found", project_lock(), project_marker, wait_for_expiry)
    assert state()[0]["attached_principal_id"] == attached["principal_id"]
    call(peer, principal + "/keys" + scope, 201, method="POST", headers=owner, body={})
    call(port, attach, 204, method="PUT", headers=owner, body=attachment)
    assert state()[0]["attached_principal_id"] == reserve["principal_id"]
    call(peer, principal + scope, 204, method="DELETE", headers=owner)
    assert state()[0]["attached_principal_id"] is None
    print("PASS project attachment required a currently live key after waiting and recovered after rotation")


def verify_project_grant_authority(port, peer, directory, settings):
    sql, lock, waiting = project_fixture_database(directory, settings)
    owner, account, project = provision(port)
    scope = "?" + urlencode({"account_id": account})
    projects = "/v1/projects" + scope
    grants = f"/v1/projects/{project}/grants"

    def join(role):
        login = {"email": f"project-grant-{token_hex(8)}@example.test", "password": token_hex(24)}
        invite, _ = call(port, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                         body={"email": login["email"], "role": role})
        user, headers = call(port, "/v1/auth/signup", 201, method="POST", body={**login, "invitation": invite["code"]})
        return user["user"]["id"], {"Cookie": headers["Set-Cookie"].split(";", 1)[0]}, login

    actor, _, login = join("admin")
    member, member_auth, _ = join("member")
    target = grants + f"/{member}" + scope
    body = {"role": "client_viewer", "client_ref": "studio-grant"}

    def admin_login():
        _, headers = call(peer, "/v1/auth/login", 200, method="POST", body=login)
        return {"Cookie": headers["Set-Cookie"].split(";", 1)[0]}

    def membership(user):
        return sql("SELECT id FROM account_members WHERE account_id = :'account' AND user_id = :'user'",
                   account=account, user=user)

    member_id = membership(member)
    call(port, target, 204, method="PUT", headers=owner, body=body)
    visible, _ = call(port, projects, 200, headers=member_auth)
    default, named = visible
    assert default["is_default"] and default["role"] == "developer"
    assert (named["id"], named["role"], named["client_ref"]) == (project, "client_viewer", "studio-grant")

    def state():
        scoped_grants, _ = call(port, grants + scope, 200, headers=owner)
        counts = sql("""
            SELECT (SELECT count(*) FROM gateway_projects WHERE account_id = :'account'),
                   (SELECT count(*) FROM account_audit_logs WHERE account_id = :'account'
                      AND event IN ('gateway_project_created', 'gateway_project_grant_changed'))
        """, account=account)
        return scoped_grants, counts

    def blocked(held, marker, request, change):
        before = state()
        with ThreadPoolExecutor(max_workers=1) as tasks:
            with held:
                pending = tasks.submit(request)
                waiting(marker)
                change()
            response, headers = pending.result(timeout=8)
        assert_private_response(headers)
        assert state() == before
        return response

    project_table = "LOCK TABLE gateway_projects IN SHARE MODE;"
    grant_row = ("SELECT membership_id FROM gateway_project_grants WHERE account_id = :'account' "
                 "AND project_id = :'project' AND membership_id = :'member' FOR UPDATE\n\\gset")
    for method, path, value, held, marker in (
        ("POST", projects, {"name": "Waiting project"}, lock(project_table), "INSERT INTO gateway_projects"),
        ("GET", projects, None, lock("LOCK TABLE gateway_projects IN ACCESS EXCLUSIVE MODE;"),
         "FROM gateway_projects p LEFT JOIN"),
        ("PUT", target, {"role": "developer"}, lock(grant_row, account=account, project=project, member=member_id),
         "INSERT INTO gateway_project_grants"),
        ("DELETE", target, None, lock(grant_row, account=account, project=project, member=member_id),
         "DELETE FROM gateway_project_grants WHERE account_id"),
        ("GET", grants + scope, None, lock("LOCK TABLE gateway_project_grants IN ACCESS EXCLUSIVE MODE;"),
         'SELECT p.id AS "id: GatewayProjectId"'),
    ):
        acting = admin_login()
        denied = blocked(
            held, marker,
            lambda: call(port, path, 401, method=method, headers=acting, body=value, timeout=12),
            lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=acting),
        )
        assert denied["error"]["code"] == "unauthorized"

    acting = admin_login()

    set_role = "UPDATE account_members SET role = :'role' WHERE account_id = :'account' AND user_id = :'user'"
    listed = blocked(lock(set_role + ";", commit=True, role="member", account=account, user=actor),
                     "FOR SHARE OF a, m", lambda: call(port, projects, 200, headers=acting, timeout=12),
                     lambda: None)
    assert listed == [{**default, "role": "developer"}]
    sql(set_role, role="admin", account=account, user=actor)
    print("PASS project creation, grant writes, and access lists rechecked the current session and role")

    replacing, _, _ = join("member")
    old_membership = membership(replacing)
    replacement = "mem_0" + token_hex(13)[:25]
    replace = r"""
        SELECT id FROM accounts WHERE id = :'account' FOR UPDATE
        \gset
        DELETE FROM account_members WHERE id = :'old';
        INSERT INTO account_members (id, account_id, user_id, role)
        VALUES (:'replacement', :'account', :'user', 'member');
    """
    replace_path = grants + f"/{replacing}" + scope
    denied = blocked(
        lock(replace, commit=True, account=account, old=old_membership, replacement=replacement, user=replacing),
        "AND status = 'active' AND deleted_at IS NULL FOR SHARE",
        lambda: call(port, replace_path, 404, method="PUT", body=body, headers=owner, timeout=12),
        lambda: None,
    )
    assert denied["error"]["code"] == "not_found" and membership(replacing) == replacement
    call(port, replace_path, 204, method="PUT", body=body, headers=owner)

    another, _ = call(port, projects, 201, method="POST", headers=owner, body={"name": "Concurrent grant fixture"})
    another_grant = f"/v1/projects/{another['id']}/grants/{member}{scope}"
    with ThreadPoolExecutor(max_workers=2) as tasks:
        with lock("LOCK TABLE account_audit_logs IN SHARE MODE;"):
            grant = tasks.submit(call, port, another_grant, 204, method="PUT", headers=acting, body=body, timeout=12)
            waiting("INSERT INTO account_audit_logs")
            remove = tasks.submit(call, peer, f"/v1/accounts/{account}/members/{member}", 200,
                                  method="DELETE", headers=owner, timeout=12)
            waiting("DELETE FROM account_members")
        grant.result(timeout=8)
        remove.result(timeout=8)
    assert sql("SELECT count(*) FROM gateway_project_grants WHERE account_id = :'account' AND membership_id = :'id'",
               account=account, id=member_id) == "0"
    assert call(port, grants + scope, 200, headers=owner)[0] == [{"user_id": replacing, **body}]
    call(port, projects, 404, headers=member_auth)
    print("PASS grants stayed bound to the original membership and removal cleared concurrent grants")


def verify_usage_capacity(port, directory, settings, owner, scope, request_id, submit):
    _, lock, waiting = project_fixture_database(directory, settings)
    query = "?" + urlencode(scope)
    usage = "/v1/usage" + query
    admin = "/v1/admin/accounts"

    def report_signals():
        token = {"Authorization": "Bearer " + settings["TOKENCRAFT_CAPACITY_TOKEN"]}
        payload, headers = call(port, "/internal/capacity", 200, headers=token, timeout=2)
        assert_private_response(headers)
        return tuple(payload["usage_reports_" + field]
                     for field in ("active", "capacity", "rejected_total", "timed_out_total"))

    _, denied = call(port, "/internal/capacity", 401, headers=owner, timeout=2)
    assert_private_response(denied)
    active, capacity, rejected, timed_out = report_signals()
    assert active == 0 and capacity == 4
    with ThreadPoolExecutor(max_workers=4) as clients:
        # Only the report's key label lookup needs this table in these session requests.
        with lock("LOCK TABLE gateway_service_principals IN ACCESS EXCLUSIVE MODE;"):
            pending = [clients.submit(call, port, usage + "&group_by=api_key", 503,
                                      headers=owner, timeout=13) for _ in range(4)]
            waiting("WITH scoped_requests AS", minimum=4)
            assert report_signals() == (4, 4, rejected, timed_out)
            for path in (usage, admin):
                busy, headers = call(port, path, 503, headers=owner, timeout=2)
                assert busy["error"]["code"] == "usage_capacity" and headers["Retry-After"] == "2"
                assert_private_response(headers)
            assert report_signals() == (4, 4, rejected + 2, timed_out)
            call(port, "/ready", 200, timeout=2)
            call(port, f"/v1/requests/{request_id}" + query, 200, headers=owner, timeout=2)
            assert submit()["id"]
            for read in pending:
                response, headers = read.result(timeout=10)
                assert response["error"]["code"] == "usage_report_timeout" and "totals" not in response
                assert_private_response(headers)
    assert call(port, usage, 200, headers=owner)[0]["totals"]["requests"] == 3
    assert call(port, admin, 200, headers=owner)[0]["rows"]
    assert report_signals() == (0, 4, rejected + 2, timed_out + 4)
    print("PASS private probe tracked report occupancy, rejections, and timeouts while request traffic stayed ready")


def verify_history_capacity(port, directory, settings, owner, scope):
    _, lock, waiting = project_fixture_database(directory, settings)
    query = "?" + urlencode(scope)
    requests = "/v1/requests" + query
    models = "/v1/model-requests" + query
    usage = "/v1/usage" + query
    projects = "/v1/projects?" + urlencode({"account_id": scope["account_id"]})
    expected, _ = call(port, requests, 200, headers=owner)
    assert expected["requests"]

    def signals():
        token = {"Authorization": "Bearer " + settings["TOKENCRAFT_CAPACITY_TOKEN"]}
        payload, headers = call(port, "/internal/capacity", 200, headers=token, timeout=2)
        assert_private_response(headers)
        history = tuple(payload["request_history_" + field]
                        for field in ("active", "capacity", "rejected_total", "timed_out_total"))
        return history, payload["usage_reports_active"]

    (active, capacity, rejected, timed_out), reports = signals()
    assert (active, capacity, reports) == (0, 2, 0)
    with ThreadPoolExecutor(max_workers=4) as clients:
        with lock("LOCK TABLE gateway_usage_observations IN ACCESS EXCLUSIVE MODE;"):
            started = monotonic()
            pages = [clients.submit(call, port, path, 503, headers=owner, timeout=8) for path in (requests, models)]
            waiting("WITH page AS MATERIALIZED", minimum=2)
            busy, headers = call(port, models, 503, headers=owner, timeout=2)
            assert busy["error"]["code"] == "request_history_capacity" and headers["Retry-After"] == "2"
            assert_private_response(headers)
            call(port, requests + "&from=2026-01-01", 400, headers=owner, timeout=2)
            reports = [clients.submit(call, port, usage, 200, headers=owner, timeout=10) for _ in range(2)]
            waiting("WITH scoped_requests AS", minimum=2)
            excess, headers = call(port, usage, 503, headers=owner, timeout=2)
            assert excess["error"]["code"] == "usage_capacity" and headers["Retry-After"] == "2"
            assert_private_response(headers)
            assert signals() == ((2, 2, rejected + 1, timed_out), 2)
            call(port, "/ready", 200, timeout=2)
            call(port, projects, 200, headers=owner, timeout=2)
            for page in pages:
                error, headers = page.result(timeout=6)
                assert error["error"]["code"] == "request_history_timeout" and "requests" not in error
                assert "Retry-After" not in headers
                assert_private_response(headers)
            assert 3.8 <= monotonic() - started < 7
        assert all(report.result(timeout=4)[0]["totals"]["requests"] == len(expected["requests"]) for report in reports)
    assert call(port, requests, 200, headers=owner)[0] == expected
    history, reports = signals()
    assert history == (0, 2, rejected + 1, timed_out + 2) and reports == 0
    print("PASS both history routes shared two slots, timed out under a database lock, and left capacity for Usage and project reads")


def verify_staff_usage_authority(port, directory, settings, owner, revoke):
    _, lock, waiting = project_fixture_database(directory, settings)
    with ThreadPoolExecutor(max_workers=1) as clients:
        with lock("LOCK TABLE gateway_supplier_settlements IN ACCESS EXCLUSIVE MODE;"):
            pending = clients.submit(call, port, "/v1/admin/accounts", 403, headers=owner, timeout=10)
            waiting("coalesce(business_name, name, placeholder_business_name)")
            revoke()
        denied, headers = pending.result(timeout=8)
    assert denied["error"]["code"] == "forbidden" and "rows" not in denied
    assert_private_response(headers)
    print("PASS staff reports confirm the current operator before returning totals")


def verify_usage_read_authority(port, peer, directory, settings, owner, scope, project_key, legacy_key):
    _, lock, waiting = project_fixture_database(directory, settings)
    account, project = scope["account_id"], scope["project_id"]
    suffix = "?" + urlencode({"account_id": account})
    report = "/v1/usage?" + urlencode(scope)
    login = {"email": f"usage-viewer-{token_hex(8)}@example.test", "password": token_hex(24)}
    invite, _ = call(peer, f"/v1/accounts/{account}/invitations", 200, method="POST", headers=owner,
                     body={"email": login["email"], "role": "member"})
    user, signed_in = call(peer, "/v1/auth/signup", 201, method="POST",
                           body={**login, "invitation": invite["code"]})
    viewer = {"Cookie": signed_in["Set-Cookie"].split(";", 1)[0]}
    grant = f"/v1/projects/{project}/grants/{user['user']['id']}" + suffix

    def set_grant(role, **fields):
        call(peer, grant, 204, method="PUT", headers=owner, body={"role": role, **fields})

    def finish_read(auth, expected, change, *, client=None, url=report):
        if client:
            url += "&" + urlencode({"client_ref": client})
        with ThreadPoolExecutor(max_workers=1) as clients:
            with lock("LOCK TABLE gateway_usage_observations IN ACCESS EXCLUSIVE MODE;"):
                pending = clients.submit(call, port, url, expected, headers=auth, timeout=12)
                waiting("WITH scoped_requests AS")
                change()
            body, headers = pending.result(timeout=8)
        assert_private_response(headers)
        if expected != 200:
            assert body["error"]["code"] == {401: "unauthorized", 404: "not_found"}[expected]
            assert "totals" not in body and "groups" not in body
        return body

    set_grant("billing_viewer")
    assert call(port, report, 200, headers=viewer)[0]["totals"]["requests"] == 3

    def narrow():
        set_grant("client_viewer", client_ref="client-a")

    finish_read(viewer, 404, narrow)
    set_grant("billing_viewer")
    limited = finish_read(viewer, 200, narrow, client="client-a")
    assert limited["client_ref"] == "client-a" and limited["totals"]["requests"] == 2
    finish_read(viewer, 401, lambda: call(peer, "/v1/auth/logout", 200, method="POST", headers=viewer))
    finish_read(bearer(project_key), 401, lambda: call(
        peer, f"/v1/projects/{project}/keys/{project_key['id']}" + suffix, 204, method="DELETE", headers=owner,
    ))
    finish_read({"Authorization": f"Bearer {legacy_key['secret']}"}, 401, lambda: call(
        peer, f"/v1/accounts/{account}/api_keys/{legacy_key['api_key']['id']}", 200, method="DELETE", headers=owner,
    ), url="/v1/usage")
    print("PASS Usage reports honor current client grants, sessions, project keys and account keys")


def verify_usage_pages(port, directory, settings):
    owner, account, project = provision(port)
    sql, _, _ = project_fixture_database(directory, settings)
    sql("""
        INSERT INTO gateway_requests (
            id, account_id, project_id, actor_id, idempotency_digest, intent_digest, client_ref, model,
            offer_id, provider, quote, adapter, estimated_usd_nanos, dispatched_at, succeeded_at
        )
        SELECT 'usage_page_fixture_' || n, :'account', :'project', 'usage_page_fixture',
               lpad(to_hex(n), 64, '0'), repeat('0', 64),
               CASE WHEN n > 0 THEN 'client-' || lpad(n::text, 2, '0') END,
               'runtime_image', 'fixture', 'self_hosted', '{}', 'connector_queue', 100, now(), now()
        FROM generate_series(0, 52) n;
        INSERT INTO gateway_usage_observations (
            account_id, request_id, attempt_number, source, output_count, reported_at, charge_unit, charge_quantity
        )
        SELECT :'account', 'usage_page_fixture_' || n, 1, 'connector_charge', 0, now(), 'credit',
               CASE WHEN n = 0 THEN 1.50 WHEN n = 1 THEN 0.00 ELSE n * 0.01 END
        FROM generate_series(0, 52) n WHERE n <> 2
    """, account=account, project=project)

    def page(expected=200, **filters):
        query = urlencode({"account_id": account, "project_id": project, "group_by": "client", **filters})
        result, headers = call(port, "/v1/usage?" + query, expected, headers=owner)
        assert_private_response(headers)
        return result

    def charge(quantity, observations=1):
        return [{"provider": "self_hosted", "unit": "credit", "quantity": quantity, "observations": observations}]

    first = page()
    assert first["totals"]["requests"] == 53 and first["totals"]["provider_charges"] == charge("15.25", 52)
    assert [row["key"] for row in first["groups"]] == [None, *(f"client-{n:02d}" for n in range(1, 50))]
    assert first["groups"][0]["provider_charges"] == charge("1.50")
    assert first["groups"][1]["provider_charges"] == charge("0.00")
    assert "provider_charges" not in first["groups"][2]
    assert first["next_after"] == "client-49"

    second = page(after=first["next_after"])
    assert second["totals"] == first["totals"] and second["next_after"] is None
    assert [row["key"] for row in second["groups"]] == ["client-50", "client-51", "client-52"]
    assert [row["provider_charges"] for row in second["groups"]] == [charge(f"0.{n}") for n in range(50, 53)]

    past_end = page(after="client-52")
    assert past_end["totals"] == first["totals"] and past_end["groups"] == [] and past_end["next_after"] is None
    print("PASS Usage pages preserve grand totals and exact native charges for visible groups")

    single = page(limit=1)
    assert single["groups"] == first["groups"][:1] and single["next_after"] is not None
    attributed = page(limit=1, after=single["next_after"])
    assert attributed["groups"] == first["groups"][1:2] and attributed["next_after"] == "client-01"
    assert attributed["totals"] == single["totals"] == first["totals"]
    for invalid in (0, 93):
        assert page(400, limit=invalid)["error"]["message"] == "limit must be 1 to 92"

    sql("""
        INSERT INTO gateway_requests (
            id, account_id, project_id, actor_id, idempotency_digest, intent_digest, client_ref, model,
            offer_id, provider, quote, adapter, estimated_usd_nanos, created_at, dispatched_at, succeeded_at
        )
        SELECT 'usage_day_fixture_' || n, :'account', :'project', 'usage_day_fixture',
               lpad(to_hex(n), 64, '0'), repeat('0', 64), 'day-client',
               'runtime_image', 'fixture', 'self_hosted', '{}', 'connector_queue', 100, day, day, day
        FROM generate_series(0, 92) n
        CROSS JOIN LATERAL (SELECT '2020-01-01T00:00:00Z'::timestamptz + least(n, 91) * interval '24 hours' AS day) t
    """, account=account, project=project)
    window = {"from": "2020-01-01", "to": "2020-04-02", "group_by": "day", "client_ref": "day-client"}
    full = page(limit=92, **window)
    first_day_page = page(**window)
    remaining_days = page(after=first_day_page["next_after"], **window)
    assert len(first_day_page["groups"]) == 50 and len(remaining_days["groups"]) == 42
    assert len(full["groups"]) == 92 and full["next_after"] is None
    assert full["groups"] == first_day_page["groups"] + remaining_days["groups"]
    assert full["totals"]["requests"] == sum(row["requests"] for row in full["groups"]) == 93
    assert full["totals"]["estimated_usd_nanos"] == "9300"
    assert all(row["requests"] == 1 for row in full["groups"][:-1]) and full["groups"][-1]["requests"] == 2
    print("PASS Usage limit bounds, unattributed continuation and complete 92-day totals")


def verify_key_history_pages(port, directory, settings, owner, scope, request_id, old, rotated):
    sql, _, _ = project_fixture_database(directory, settings)
    trace = "e" * 32
    sql("""
        INSERT INTO gateway_requests (
            id, account_id, project_id, actor_id, idempotency_digest, intent_digest, client_ref,
            model, offer_id, provider, quote, adapter, estimated_usd_nanos, created_at, admitting_key_id,
            trace_id, admission_span_id, caller_trace_id, caller_span_id, dispatched_at, succeeded_at
        )
        SELECT 'req_' || lpad((7000 + n)::text, 26, '0'), r.account_id, r.project_id, r.actor_id,
               lpad(to_hex(n), 64, '0'), r.intent_digest,
               CASE WHEN n % 5 = 0 THEN 'client-b' ELSE 'client-a' END,
               r.model, r.offer_id, r.provider, r.quote, r.adapter, r.estimated_usd_nanos,
               now() - n * interval '1 minute', CASE WHEN n <= 40 THEN :'old' ELSE :'rotated' END,
               CASE WHEN n % 3 = 0 THEN :'trace' ELSE lpad(to_hex(n), 32, '0') END, repeat('a', 16),
               CASE WHEN n % 3 = 1 OR n % 6 = 0 THEN :'trace' END,
               CASE WHEN n % 3 = 1 OR n % 6 = 0 THEN repeat('b', 16) END, now(), now()
        FROM gateway_requests r CROSS JOIN generate_series(1, 50) n
        WHERE r.id = :'id' AND r.account_id = :'account' AND r.project_id = :'project'
        ORDER BY n;
        INSERT INTO gateway_supplier_settlements (
            request_id, revision, amount_usd_nanos, delta_usd_nanos, evidence_ref, idempotency_digest
        )
        SELECT r.id, revision, CASE WHEN n % 7 = 0 THEN 0 ELSE 100 * revision + n END,
               0, 'history-fixture', lpad(to_hex(revision), 64, '0')
        FROM generate_series(1, 50) n
        JOIN gateway_requests r ON r.id = 'req_' || lpad((7000 + n)::text, 26, '0')
        CROSS JOIN generate_series(1, 2) revision
        WHERE r.account_id = :'account' AND r.project_id = :'project' AND n % 4 <> 0
        ORDER BY n, revision;
        INSERT INTO gateway_provider_attempts (
            request_id, account_id, attempt_number, provider_handle, submitted_at,
            complete_after, completed_at, reported_usd_nanos
        )
        SELECT r.id, r.account_id, 1, 'history-fixture', now(), now(), now(), evidence.amount
        FROM (VALUES (4, 0), (8, 8), (12, 12)) AS evidence(n, amount)
        JOIN gateway_requests r ON r.id = 'req_' || lpad((7000 + evidence.n)::text, 26, '0')
        WHERE r.account_id = :'account' AND r.project_id = :'project';
        INSERT INTO gateway_usage_observations (
            account_id, request_id, attempt_number, source, amount_usd_nanos, output_count, reported_at
        )
        SELECT r.account_id, r.id, 1, evidence.source, evidence.amount, 1, now()
        FROM (VALUES (8, 'local_chat_report', NULL), (8, 'openrouter_report', 40),
                     (12, 'local_chat_report', 0), (16, 'local_chat_report', NULL),
                     (16, 'openrouter_report', 41), (20, 'openrouter_report', 15),
                     (49, 'openrouter_report', 49)) AS evidence(n, source, amount)
        JOIN gateway_requests r ON r.id = 'req_' || lpad((7000 + evidence.n)::text, 26, '0')
        WHERE r.account_id = :'account' AND r.project_id = :'project'
    """, id=request_id, old=old["id"], rotated=rotated["id"], trace=trace,
        account=scope["account_id"], project=scope["project_id"])

    def ids(high, low):
        return [f"req_{7000 + n:026d}" for n in range(high, low - 1, -1) if n % 5 != 0]

    for route in ("/v1/requests", "/v1/model-requests"):
        def read_page(**filters):
            query = urlencode({**scope, "client_ref": "client-a", "api_key_ref": old["principal_id"], **filters})
            page, headers = call(port, route + "?" + query, 200, headers=owner)
            assert_private_response(headers)
            return page

        def read(**filters):
            page = read_page(**filters)
            return [row["id"] for row in page["requests"]], page["next_after"]

        for credential, expected in (({}, ids(50, 1)), ({"credential_id": old["id"]}, ids(40, 1))):
            expected.append(request_id)
            first, cursor = read(**credential)
            assert first == expected[:25] and cursor == first[-1]
            second, cursor = read(after=cursor, **credential)
            assert second == expected[25:] and cursor is None
            assert read(after=second[-1], **credential) == ([], None)
        assert read(credential_id=rotated["id"]) == (ids(50, 41), None)
        assert read(after=f"req_{7050:026d}") == ([], None)
        expected = [f"req_{7000 + n:026d}" for n in range(50, 0, -1) if n % 5 != 0 and n % 3 != 2]
        first, cursor = read(trace_id=trace)
        assert first == expected[:25] and cursor == first[-1]
        assert read(trace_id=trace, after=cursor) == (expected[25:], None)
        assert read(trace_id=trace, after=f"req_{7050:026d}") == ([], None)
        assert read(trace_id="d" * 32) == ([], None)
        settled = {"cost_state": "supplier_settled"}
        expected = [f"req_{7000 + n:026d}" for n in range(50, 0, -1) if n % 5 != 0 and n % 4 != 0]
        expected.append(request_id)
        first = read_page(**settled)
        assert [row["id"] for row in first["requests"]] == expected[:25]
        assert all(row["supplier_settlement"]["revision"] == 2 for row in first["requests"])
        assert first["requests"][0]["supplier_settlement"]["amount_usd_nanos"] == "0"
        assert first["requests"][0]["upstream"]["reported_usd_nanos"] == "49"
        assert first["next_after"] == expected[24]
        assert read(**settled, status="succeeded", after=first["next_after"]) == (expected[25:], None)
        assert read(**settled, status="failed") == ([], None)
        assert read(**settled, after=f"req_{7050:026d}") == ([], None)
        assert read(cost_state="mock_reported", status="succeeded") == ([f"req_{n:026d}" for n in (7008, 7004)], None)
        provider, = read_page(cost_state="provider_reported")["requests"]
        assert provider["id"] == f"req_{7012:026d}" and provider["upstream"]["reported_usd_nanos"] == "0"
        estimates = [f"req_{7000 + n:026d}" for n in range(50, 0, -1)
                     if n % 5 != 0 and n % 4 == 0 and n not in (4, 8, 12)]
        assert read(cost_state="estimated") == (estimates, None)
    print("PASS request history pages by stable key, credential, and deduplicated trace within the authorized client")
    print("PASS settled history paginates without duplicate revisions and includes a zero-dollar correction")
    print("PASS history preserves cost precedence, first-source nulls, and complete evidence on returned rows")


def verify(gateway, admin, directory, settings, owner, account, project):
    # Use the queued image fixture to accept prompts without contacting a provider.
    with backpressure_api(gateway, directory, settings) as port:
        def get(path, auth, expected=200, **filters):
            suffix = f"?{urlencode(filters)}" if filters else ""
            return call(port, path + suffix, expected, headers=auth)[0]

        def post(path, auth, body, expected=201):
            return call(port, path, expected, method="POST", headers=auth, body=body)[0]

        def issue(session, account_id, project_id, label, *, bound_client=None):
            body = {"name": label, "scopes": SCOPES}
            if bound_client:
                body["client_ref"] = bound_client
            return post(f"/v1/projects/{project_id}/service-principals?account_id={account_id}", session, body)

        def quoted(key, client, sequence):
            quote = post(f"/v1/quotes/scoped?{urlencode({'client_ref': client})}", bearer(key), {
                "model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
            }, 200)
            return {"quote_id": quote["id"], "input": quote["input"],
                    "client_ref": client, "image_prompt": f"Synthetic report fixture {sequence}"}

        def submit(key, body, replay, status=202):
            return post("/v1/requests", {**bearer(key), "Idempotency-Key": replay}, body, status)

        def history(auth, **filters):
            return {row["id"]: row for row in get("/v1/requests", auth, **filters)["requests"]}

        scope = {"account_id": account, "project_id": project}
        other_owner, other_account, other_project = provision(port)
        sibling = post(f"/v1/projects?account_id={account}", owner, {"name": "Sibling project"})["id"]
        worker = issue(owner, account, project, "Rendering service")
        sibling_key = issue(owner, account, sibling, "Sibling service")
        separate = issue(owner, account, project, "Downstream service", bound_client="client-a")
        unused = issue(owner, account, project, "Unused service")
        cross_account = issue(other_owner, other_account, other_project, "Another account")

        original_body = quoted(worker, "client-a", 1)
        retry = token_hex(16)
        first = submit(worker, original_body, retry)
        rotated = post(
            f"/v1/projects/{project}/service-principals/{worker['principal_id']}/keys?account_id={account}", owner, {},
        )
        assert rotated["id"] != worker["id"] and rotated["principal_id"] == worker["principal_id"]
        assert submit(rotated, original_body, retry, 200) == first
        second = submit(rotated, quoted(rotated, "client-b", 2), token_hex(16))
        third = submit(separate, quoted(separate, "client-a", 3), token_hex(16))
        submit(cross_account, quoted(cross_account, "client-a", 4), token_hex(16))
        post("/v1/image", {**bearer(sibling_key), "X-TokenCraft-Client-Ref": "client-a",
                           "Idempotency-Key": token_hex(16)}, {
            "model": "runtime_image", "task": "text_to_image", "prompt": "Synthetic flat request",
            "aspect_ratio": "4:3", "count": 1,
        }, 202)
        sibling_scope = {"account_id": account, "project_id": sibling}
        def submit_as_owner(prompt):
            session_quote = post(f"/v1/quotes/scoped?{urlencode(sibling_scope)}", owner, {
                "model": "runtime_image", "workload": {"kind": "image", "count": 1, "aspect_ratio": "4:3"},
            }, 200)
            return post("/v1/requests", {**owner, "Idempotency-Key": token_hex(16)}, {
                **sibling_scope, "quote_id": session_quote["id"], "input": session_quote["input"],
                "image_prompt": prompt,
            }, 202)

        session_request = submit_as_owner("Synthetic session request")
        session_groups = get("/v1/usage", owner, **sibling_scope, group_by="api_key")["groups"]
        assert next(row for row in session_groups if row["key"] is None)["requests"] == 1
        assert set(history(owner, **sibling_scope, api_key_unattributed="true")) == {session_request["id"]}
        call(port, f"/v1/projects/{project}/keys/{worker['id']}?account_id={account}", 204,
             method="DELETE", headers=owner)

        report = get("/v1/usage", owner, **scope, group_by="api_key")
        groups = {row["key"]: row for row in report["groups"]}
        assert report["totals"]["requests"] == 3
        assert groups[worker["principal_id"]]["requests"] == 2
        assert groups[worker["principal_id"]]["key_label"] == "Rendering service"
        assert groups[separate["principal_id"]]["requests"] == 1
        assert sibling_key["principal_id"] not in groups and cross_account["principal_id"] not in groups
        single = get("/v1/usage", owner, **scope, group_by="client",
                     api_key_ref=worker["principal_id"], client_ref="client-a")
        assert single["totals"]["requests"] == 1 and single["groups"][0]["key"] == "client-a"
        verify_scoped_request_reads(port, separate, first["id"], second["id"])
        scoped = get("/v1/usage", bearer(separate), client_ref="client-a", group_by="api_key")
        assert scoped["totals"]["requests"] == 2
        get("/v1/usage", bearer(separate), 404, client_ref="client-b", group_by="api_key")
        get("/v1/usage", other_owner, 404, **scope)
        assert get("/v1/usage", owner, **scope, credential_id=cross_account["id"])["totals"]["requests"] == 0

        records = history(owner, **scope)
        assert set(records) == {first["id"], second["id"], third["id"]}
        assert records[first["id"]]["credential_id"] == worker["id"]
        assert records[second["id"]]["credential_id"] == rotated["id"]
        assert records[first["id"]]["api_key_ref"] == records[second["id"]]["api_key_ref"] == worker["principal_id"]
        assert set(history(owner, **scope, client_ref="client-a", api_key_ref=worker["principal_id"])) == {first["id"]}
        assert set(history(owner, **scope, credential_id=rotated["id"])) == {second["id"]}
        assert get("/v1/usage", owner, **scope, credential_id=worker["id"])["totals"]["requests"] == 1
        rotated_scope = {**scope, "api_key_ref": worker["principal_id"], "credential_id": rotated["id"]}
        assert get("/v1/usage", owner, **rotated_scope, client_ref="client-b")["totals"]["requests"] == 1
        assert get("/v1/usage", owner, **rotated_scope, client_ref="client-a")["totals"]["requests"] == 0
        unrelated = {**rotated_scope, "api_key_ref": separate["principal_id"]}
        assert get("/v1/usage", owner, **unrelated, client_ref="client-b")["totals"]["requests"] == 0

        # Legacy account credentials authenticate directly against the default project.
        legacy = post(f"/v1/accounts/{account}/api_keys", owner, {"title": "Legacy account service"}, 200)
        legacy_key = {"token": legacy["secret"]}
        legacy_request = submit(legacy_key, quoted(legacy_key, "client-a", 6), token_hex(16))
        default_project = next(row["id"] for row in get("/v1/projects", owner, account_id=account)
                               if row["is_default"])
        legacy_id = legacy["api_key"]["id"]
        legacy_rows = history(owner, account_id=account, project_id=default_project, api_key_ref=legacy_id)
        assert legacy_rows[legacy_request["id"]]["credential_id"] == legacy_id
        assert history(owner, account_id=account, project_id=default_project, credential_id=legacy_id) == legacy_rows

        admin_path = "/v1/admin/accounts"
        get(admin_path, None, 401)
        get(admin_path, other_owner, 403)
        get(admin_path, bearer(rotated), 401)
        user_id = get("/v1/auth/me", owner)["user"]["id"]
        command(admin, "staff", "grant", user_id, cwd=directory, env=settings)
        instance, headers = call(port, admin_path, 200, headers=owner)
        assert_private_response(headers)
        accounts = rows_by_id(instance)
        assert accounts[account]["requests"] == 6 and accounts[other_account]["requests"] == 1
        assert int(accounts[account]["estimated_usd_nanos"]) == 7_500_000
        project_path = f"{admin_path}/{account}/projects"
        projects = rows_by_id(get(project_path, owner))
        assert projects[project]["requests"] == 3 and projects[sibling]["requests"] == 2
        assert projects[default_project]["requests"] == 1
        keys = rows_by_id(get(f"{project_path}/{project}/keys", owner))
        assert keys[worker["id"]]["requests"] == 1 and keys[worker["id"]]["status"] == "revoked"
        assert keys[rotated["id"]]["requests"] == 1 and keys[rotated["id"]]["last_used_at"]
        assert keys[rotated["id"]]["created_by_user_id"] == user_id
        assert keys[unused["id"]]["requests"] == 0 and keys[unused["id"]]["last_used_at"] is None
        assert keys[separate["id"]]["requests"] == 1 and cross_account["id"] not in keys
        assert keys[worker["id"]]["supplier_settled_usd_nanos"] is None
        assert set(keys[worker["id"]]) == {
            "id", "api_key_ref", "label", "created_by_user_id", "status", "last_used_at",
            "requests", "estimated_usd_nanos", "supplier_settled_usd_nanos",
        }
        assert not get(f"{project_path}/{other_project}/keys", owner)["rows"]
        assert rows_by_id(get(f"{project_path}/{default_project}/keys", owner))[legacy_id]["requests"] == 1
        # Seed terminal evidence in the disposable DB and emulate pre-migration rows.
        db = urlsplit(settings["DATABASE_URL"])
        database = dict(settings, PGHOST=db.hostname, PGPORT=str(db.port), PGUSER=db.username,
                        PGPASSWORD=db.password, PGDATABASE=db.path.removeprefix("/"))
        sql = (
            "UPDATE gateway_requests SET succeeded_at = clock_timestamp(), dispatched_at = clock_timestamp() "
            f"WHERE id = '{first['id']}'; "
            "UPDATE gateway_requests SET admitting_key_id = NULL "
            f"WHERE id IN ('{third['id']}', '{legacy_request['id']}');"
        )
        command(postgres_bin() / "psql", "-Xqw", "-v", "ON_ERROR_STOP=1", "-c", sql,
                cwd=directory, env=database)
        legacy_scope = {"account_id": account, "project_id": default_project, "credential_id": legacy_id}
        assert get("/v1/usage", owner, **legacy_scope)["totals"]["requests"] == 1
        assert get("/v1/usage", owner, **legacy_scope, api_key_ref=legacy_id,
                   client_ref="client-a")["totals"]["requests"] == 1
        assert get("/v1/usage", owner, **legacy_scope, api_key_ref=worker["principal_id"],
                   client_ref="client-a")["totals"]["requests"] == 0

        settle = f"/v1/projects/{project}/requests/{first['id']}/settlements?account_id={account}"
        for revision, amount in enumerate(("1900000", "1750000")):
            post(settle, {**owner, "Idempotency-Key": token_hex(16)}, {
                "expected_revision": revision, "amount_usd_nanos": amount, "evidence_ref": "fixture",
            })
        corrected = get("/v1/usage", owner, **scope, credential_id=worker["id"])
        assert corrected["totals"]["supplier_settled_usd_nanos"] == "1750000"
        assert corrected["totals"]["requests"] == 1
        assert rows_by_id(get(admin_path, owner))[account]["supplier_settled_usd_nanos"] == "1750000"
        assert rows_by_id(get(f"{project_path}/{project}/keys", owner))[worker["id"]]["supplier_settled_usd_nanos"] == "1750000"
        assert rows_by_id(get(project_path, owner))[project]["historical_project_key_requests"] == 1
        historical = history(owner, **scope, api_key_ref=separate["principal_id"])[third["id"]]
        assert "credential_id" not in historical and historical["api_key_ref"] == separate["principal_id"]

        verify_usage_capacity(port, directory, settings, owner, scope, first["id"],
                              lambda: submit_as_owner("Synthetic submission while reports wait"))
        verify_history_capacity(port, directory, settings, owner, scope)
        verify_staff_usage_authority(port, directory, settings, owner,
                                     lambda: command(admin, "staff", "revoke", user_id, cwd=directory, env=settings))
        get(admin_path, owner, 403)
        print("PASS account/client isolation, project and account keys, rotation, replay, historical attribution, cost corrections and staff access")
        peer = loopback_port()
        peer_settings = dict(settings, API_GATEWAY_PORT=str(peer), APP_BASE_URL=f"http://localhost:{peer}")
        with service("project-credential-peer", [gateway], directory, peer_settings, lambda: ready(peer)):
            verify_usage_read_authority(port, peer, directory, settings, owner, scope, rotated, legacy)
            verify_project_credential_authority(port, peer, owner, account, directory, settings)
            verify_project_grant_authority(port, peer, directory, settings)
            verify_usage_pages(peer, directory, settings)
            verify_key_history_pages(peer, directory, settings, owner, scope, first["id"], worker, rotated)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("gateway", type=Path)
    parser.add_argument("admin", type=Path)
    args = parser.parse_args()
    gateway, admin = args.gateway.resolve(), args.admin.resolve()
    with TemporaryDirectory(prefix="tokencraft-account-usage-") as temporary:
        rehearse(gateway, admin, Path(temporary),
                 verification=lambda g, d, s, owner, account, project: verify(g, admin, d, s, owner, account, project))


if __name__ == "__main__":
    main()
