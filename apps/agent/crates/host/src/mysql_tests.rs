//! Fake `mysql` and `psql` binaries record argv and stdin and keep the named objects in a state file.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use serde_json::{json, Value};

use crate::mysql::{
    escape_grant_database, mysql_database_ensure, mysql_dump, mysql_grant_ensure, mysql_restore,
    mysql_role_ensure,
};
use crate::NodeSystem;

static PATH_LOCK: Mutex<()> = Mutex::new(());

const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, re, sys
from pathlib import Path

here = Path(__file__).resolve().parent
program = Path(sys.argv[0]).name
argv = sys.argv[1:]
variable = "MYSQL_PWD" if program == "mysql" else "PGPASSWORD"
password = os.environ.get(variable, "")
expected = (here / "password").read_text()
state = json.loads((here / "state.json").read_text())
txn = {"open": False, "next_level": None, "snapshot": None, "row_reads": 0}
inserts = {"n": 0}
seen = here / "drift-seen"
first_drift = bool(state.get("drift")) and not seen.exists()
if state.get("drift") and seen.exists():
    def drift_tables(tables):
        if "parent" in tables:
            tables["parent"]["rows"] = [["2"]]
        if "child" in tables:
            tables["child"]["rows"] = [["1", "2"]]
    drift_tables(state.get("mysql_tables", {}).get("app", {}))
    drift_tables(state.get("pg_tables", {}).get("app", {}))
    state.pop("drift", None)
    (here / "state.json").write_text(json.dumps(state))

def save():
    if program == "psql" and txn["open"]:
        return
    (here / "state.json").write_text(json.dumps(state))

def fail(message):
    sys.stderr.write(message + "\n")
    sys.stderr.flush()
    (here / "client-error").write_text(message + "\n")
    sys.exit(1)

def ident(value):
    return re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", value) is not None

def unquote(text):
    if not text.startswith("'"):
        return None
    chars = []
    index = 1
    while index < len(text):
        if text.startswith("\\\\", index):
            chars.append("\\")
            index += 2
        elif text.startswith("''", index):
            chars.append("'")
            index += 2
        elif text[index] == "'":
            return "".join(chars), text[index + 1:]
        else:
            chars.append(text[index])
            index += 1
    return None

def flag(name):
    if name in argv:
        return argv[argv.index(name) + 1]
    return ""

def hex_field(value):
    if value is None:
        return "\\N"
    return value.encode().hex()

def split_args(text):
    parts, depth, start = [], 0, 0
    for index, char in enumerate(text):
        if char == "(":
            depth += 1
        elif char == ")":
            depth -= 1
        elif char == "," and depth == 0:
            parts.append(text[start:index].strip())
            start = index + 1
    parts.append(text[start:].strip())
    return parts

def unhex_mysql(token):
    if token == "NULL":
        return None
    found = re.fullmatch(r"CONVERT\(UNHEX\('([0-9a-f]*)'\) USING utf8mb4\)", token)
    if not found:
        fail("value")
    return bytes.fromhex(found.group(1)).decode()

def unhex_postgres(token):
    if token == "NULL":
        return None
    found = re.fullmatch(r"convert_from\(decode\('([0-9a-f]*)', 'hex'\), 'UTF8'\)", token)
    if not found:
        fail("value")
    return bytes.fromhex(found.group(1)).decode()

def rows_of(body, decode):
    body = body.strip()
    if not (body.startswith("(") and body.endswith(")")):
        fail("values")
    tuples = body[1:-1].split("), (")
    return [list(map(decode, split_args(item))) for item in tuples]

def batch_escape(value):
    out = []
    for char in value:
        if char == "\\":
            out.append("\\\\")
        elif char == "\t":
            out.append("\\t")
        elif char == "\n":
            out.append("\\n")
        elif char == "\r":
            out.append("\\r")
        elif char == "\0":
            out.append("\\0")
        else:
            out.append(char)
    return "".join(out)

def emit(fields):
    rendered = []
    for field in fields:
        text = "" if field is None else str(field)
        if program == "mysql":
            text = batch_escape(text)
        rendered.append(text)
    sys.stdout.write("\t".join(rendered) + "\n")

def column_parts(column):
    opts = column[2] if len(column) > 2 and isinstance(column[2], dict) else {}
    return column[0], column[1], opts

def mysql_table_collation(table):
    named = table.get("collation")
    if named:
        return named
    return state.get("mysql_collation", "utf8mb4_0900_ai_ci")

def mysql_server_collation():
    return state.get("mysql_server_collation", state.get("mysql_collation", "utf8mb4_0900_ai_ci"))

def mysql_column_row(column, table):
    name, kind, opts = column_parts(column)
    default = opts.get("default")
    textual = kind in ("text", "tinytext", "mediumtext", "longtext")
    collation = ""
    if textual:
        collation = opts.get("collation", mysql_table_collation(table))
    elif opts.get("collation"):
        collation = str(opts["collation"])
    return [name, kind, opts.get("nullable", "YES"), "NULL" if default is None else str(default), opts.get("extra", ""), collation]

def pg_column_row(column):
    name, kind, opts = column_parts(column)
    preset = {
        "smallint": ("", "16", "0", ""),
        "integer": ("", "32", "0", ""),
        "bigint": ("", "64", "0", ""),
        "boolean": ("", "", "", ""),
        "text": ("", "", "", ""),
        "date": ("", "", "", ""),
        "timestamp without time zone": ("", "", "", "6"),
    }
    chars, precision, scale, datetime = preset.get(kind, ("", "", "", ""))
    if "max_length" in opts:
        chars = str(opts["max_length"])
    if "datetime_precision" in opts:
        datetime = str(opts["datetime_precision"])
    default = opts.get("default")
    return [name, kind, opts.get("nullable", "YES"), "NULL" if default is None else str(default), "YES" if opts.get("identity") else "NO", chars, precision, scale, datetime, opts.get("generated", "NEVER"), opts.get("domain", "")]

def constraint_count(table):
    if not table:
        return "0"
    if table.get("constraints") is not None:
        return str(table["constraints"])
    if table.get("primary_key"):
        return "1"
    return "0"

def index_count(table):
    if not table:
        return "0"
    if table.get("indexes") is not None:
        return str(table["indexes"])
    if table.get("primary_key") or table.get("constraints"):
        return "1"
    return "0"

def mysql_tables(database):
    return state.setdefault("mysql_tables", {}).setdefault(database, {})

def pg_bucket(database, schema):
    if schema == "public":
        return state.setdefault("pg_tables", {}).setdefault(database, {})
    return state.setdefault("pg_neighbors", {}).setdefault(database, {}).setdefault(schema, {})

def lookup_table(database, name):
    if program == "mysql":
        return mysql_tables(database).get(name)
    return state.get("pg_tables", {}).get(database, {}).get(name)

def cell_text(value, kind):
    if kind == "boolean":
        return {True: "t", False: "f", "t": "t", "f": "f", "true": "t", "false": "f"}.get(value, str(value))
    return str(value)

def emit_table_rows(table):
    kinds = [column_parts(column)[1] for column in table["columns"]]
    for row in table["rows"]:
        fields = []
        for value, kind in zip(row, kinds):
            if value is None:
                fields.extend(["N", ""])
            else:
                fields.extend(["V", cell_text(value, kind).encode().hex()])
        emit(fields)

def parse_defs(body, quote):
    columns = []
    for part in body.split(", "):
        matched = re.fullmatch(quote + r"([^" + quote + r"]*)" + quote + r" (.+)", part)
        if not matched:
            fail("column")
        columns.append([matched.group(1), matched.group(2)])
    return columns

def parse_mysql_defs(body, table_collation):
    columns = []
    textual = ("text", "tinytext", "mediumtext", "longtext")
    for part in body.split(", "):
        matched = re.fullmatch(r"`([^`]*)` ([A-Za-z]+)(?: COLLATE ([A-Za-z0-9_]+))?", part)
        if not matched:
            fail("column")
        name, kind, collation = matched.group(1), matched.group(2), matched.group(3)
        column = [name, kind]
        if kind in textual:
            column.append({"collation": collation or table_collation})
        elif collation:
            fail("collation")
        columns.append(column)
    return columns

def parse_mysql_token(token):
    token = token.strip()
    if token == "NULL":
        return None
    found = re.fullmatch(r"CAST\(CONVERT\(UNHEX\('([0-9a-f]*)'\) USING utf8mb4\) AS (SIGNED|DATE|DATETIME)\)", token)
    if found:
        text = bytes.fromhex(found.group(1)).decode()
        if found.group(2) == "SIGNED":
            return str(int(text))
        return text
    found = re.fullmatch(r"CONVERT\(UNHEX\('([0-9a-f]*)'\) USING utf8mb4\)", token)
    if not found:
        fail("value")
    return bytes.fromhex(found.group(1)).decode()

def parse_postgres_token(token):
    token = token.strip()
    if token == "NULL":
        return None
    found = re.fullmatch(r"CAST\(convert_from\(decode\('([0-9a-f]*)', 'hex'\), 'UTF8'\) AS (.+)\)", token)
    if not found:
        fail("value")
    text = bytes.fromhex(found.group(1)).decode()
    kind = found.group(2)
    if kind in ("integer", "bigint", "smallint"):
        return str(int(text))
    if kind == "boolean":
        mapped = {"t": "t", "f": "f", "true": "t", "false": "f", "1": "t", "0": "f"}
        if text not in mapped:
            fail("bool")
        return mapped[text]
    return text

def note_insert(sql):
    inserts["n"] += 1
    fail_at = state.get("fail_insert")
    if fail_at and inserts["n"] == int(fail_at):
        marker = state.get("marker", "ROWMARKER9f3a")
        fail("ERROR:  45000: Failing row contains (" + marker + ") SQL " + sql)

def handle_snapshot(sql):
    if sql == "SELECT '.snap-end.'":
        emit([".snap-end."])
        return True
    if sql in ("START TRANSACTION WITH CONSISTENT SNAPSHOT", "COMMIT", "ROLLBACK"):
        if sql == "START TRANSACTION WITH CONSISTENT SNAPSHOT":
            level = txn.get("next_level") or state.get("mysql_isolation", "REPEATABLE READ")
            txn["next_level"] = None
            txn["row_reads"] = 0
            txn["snapshot"] = json.loads(json.dumps(state.get("mysql_tables", {}))) if level == "REPEATABLE READ" else None
        elif sql == "COMMIT":
            txn["open"] = False
            txn["snapshot"] = None
            (here / "state.json").write_text(json.dumps(state))
        elif sql == "ROLLBACK":
            txn["open"] = False
            txn["snapshot"] = None
            loaded = json.loads((here / "state.json").read_text())
            state.clear()
            state.update(loaded)
        return True
    found = re.fullmatch(r"SET TRANSACTION ISOLATION LEVEL (REPEATABLE READ|READ COMMITTED)", sql)
    if found:
        txn["next_level"] = found.group(1)
        return True
    found = re.fullmatch(r"SELECT engine, IFNULL\(table_collation, ''\) FROM information_schema\.tables WHERE table_schema = '([^']*)' AND table_name = '([^']*)'", sql)
    if found:
        table = state.get("mysql_tables", {}).get(found.group(1), {}).get(found.group(2))
        if table is not None:
            emit([table.get("engine", "InnoDB"), mysql_table_collation(table)])
        return True
    if sql == "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY":
        return True
    if sql == "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ":
        txn["open"] = True
        return True
    found = re.fullmatch(r"SELECT table_name, engine, IFNULL\(table_collation, ''\) FROM information_schema\.tables WHERE table_schema = '([^']*)' AND table_type = 'BASE TABLE' ORDER BY table_name", sql)
    if found:
        bucket = state.get("mysql_tables", {}).get(found.group(1), {})
        for name in sorted(bucket):
            emit([name, bucket[name].get("engine", "InnoDB"), mysql_table_collation(bucket[name])])
        return True
    found = re.fullmatch(r"SELECT table_name FROM information_schema\.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY table_name", sql)
    if found and program == "psql":
        bucket = state.get("pg_tables", {}).get(flag("--dbname"), {})
        for name in sorted(bucket):
            emit([name])
        return True
    found = re.fullmatch(r"SELECT COUNT\(\*\) FROM information_schema\.table_constraints WHERE table_schema = '([^']*)' AND table_name = '([^']*)'", sql)
    if found:
        database = flag("--database") if program == "mysql" else flag("--dbname")
        emit([constraint_count(lookup_table(database, found.group(2)))])
        return True
    found = re.fullmatch(r"SELECT COUNT\(\*\) FROM information_schema\.statistics WHERE table_schema = '([^']*)' AND table_name = '([^']*)'", sql)
    if found:
        emit([index_count(lookup_table(flag("--database"), found.group(2)))])
        return True
    found = re.fullmatch(r"SELECT COUNT\(\*\) FROM pg_index i JOIN pg_class c ON c\.oid = i\.indrelid JOIN pg_namespace n ON n\.oid = c\.relnamespace WHERE n\.nspname = 'public' AND c\.relname = '([^']*)'", sql)
    if found:
        emit([index_count(lookup_table(flag("--dbname"), found.group(1)))])
        return True
    if "FROM information_schema.columns WHERE" in sql:
        found = re.search(r"table_schema = '([^']*)' AND table_name = '([^']*)'", sql)
        if not found:
            fail("columns")
        database = flag("--database") if program == "mysql" else flag("--dbname")
        table = lookup_table(database, found.group(2))
        if table is None:
            fail("table missing")
        for column in table["columns"]:
            emit(mysql_column_row(column, table) if program == "mysql" else pg_column_row(column))
        return True
    found = re.fullmatch(r"SELECT .+ FROM `([^`]*)`\.`([^`]*)` ORDER BY .+", sql)
    if found and "HEX(CAST" in sql:
        database, name = found.group(1), found.group(2)
        if txn.get("snapshot") is not None:
            table = txn["snapshot"].get(database, {}).get(name)
        else:
            table = mysql_tables(database).get(name)
        if table is None:
            fail("table missing")
        emit_table_rows(table)
        if state.get("commit_during_dump"):
            txn["row_reads"] = txn.get("row_reads", 0) + 1
            if txn["row_reads"] == 1:
                live = state.get("mysql_tables", {}).get(database, {})
                if "parent" in live:
                    live["parent"]["rows"] = [["2"]]
                if "child" in live:
                    live["child"]["rows"] = [["1", "2"]]
                save()
        return True
    found = re.fullmatch(r'SELECT .+ FROM "([^"]*)"\."([^"]*)" ORDER BY .+', sql)
    if found and "encode(convert_to" in sql:
        table = pg_bucket(flag("--dbname"), found.group(1)).get(found.group(2))
        if table is None:
            fail("table missing")
        emit_table_rows(table)
        return True
    found = re.fullmatch(r"CREATE TABLE `([^`]*)`\.`([^`]*)` \((.+)\) ENGINE=InnoDB(?: COLLATE=([A-Za-z0-9_]+))?", sql)
    if found:
        database, name, body, named = found.groups()
        bucket = mysql_tables(database)
        if name in bucket:
            fail("table exists")
        engine = state.get("mysql_stage_engine", "InnoDB")
        table_collation = named or mysql_server_collation()
        table = {"columns": parse_mysql_defs(body, table_collation), "rows": [], "collation": table_collation}
        if engine != "InnoDB":
            table["engine"] = engine
        bucket[name] = table
        save()
        return True
    found = re.fullmatch(r'CREATE TABLE "([^"]*)"\."([^"]*)" \((.+)\)', sql)
    if found:
        schema, name, body = found.groups()
        bucket = pg_bucket(flag("--dbname"), schema)
        if name in bucket:
            fail("table exists")
        bucket[name] = {"columns": parse_defs(body, '"'), "rows": []}
        save()
        return True
    found = re.fullmatch(r"INSERT INTO `([^`]*)`\.`([^`]*)` \((.+)\) VALUES (.+)", sql)
    if found:
        note_insert(sql)
        database, name, _cols, body = found.groups()
        table = mysql_tables(database).get(name)
        if table is None:
            fail("table missing")
        table["rows"].extend(rows_of(body, parse_mysql_token))
        save()
        return True
    found = re.fullmatch(r'INSERT INTO "([^"]*)"\."([^"]*)" \((.+)\) VALUES (.+)', sql)
    if found:
        note_insert(sql)
        schema, name, _cols, body = found.groups()
        table = pg_bucket(flag("--dbname"), schema).get(name)
        if table is None:
            fail("table missing")
        table["rows"].extend(rows_of(body, parse_postgres_token))
        save()
        return True
    found = re.fullmatch(r"RENAME TABLE (.+)", sql)
    if found:
        pairs = re.findall(r"`([^`]*)`\.`([^`]*)` TO `([^`]*)`\.`([^`]*)`", sql)
        if not pairs:
            fail("rename")
        planned = {}
        for src_db, src, dst_db, dst in pairs:
            planned.setdefault(src_db, dict(mysql_tables(src_db)))
            planned.setdefault(dst_db, dict(mysql_tables(dst_db)))
        moved = []
        for src_db, src, dst_db, dst in pairs:
            if src not in planned[src_db]:
                fail("table missing")
            moved.append((dst_db, dst, planned[src_db].pop(src)))
        for dst_db, dst, table in moved:
            if dst in planned[dst_db]:
                fail("rename target")
            planned[dst_db][dst] = table
        for database, bucket in planned.items():
            state.setdefault("mysql_tables", {})[database] = bucket
        save()
        return True
    found = re.fullmatch(r"DROP TABLE (IF EXISTS )?(.+)", sql)
    if found and program == "mysql":
        optional, listed = found.groups()
        for database, name in re.findall(r"`([^`]*)`\.`([^`]*)`", listed):
            bucket = mysql_tables(database)
            if name not in bucket:
                if optional:
                    continue
                fail("table missing")
            del bucket[name]
        save()
        return True
    found = re.fullmatch(r'DROP TABLE "([^"]*)"\."([^"]*)"', sql)
    if found:
        schema, name = found.groups()
        bucket = pg_bucket(flag("--dbname"), schema)
        if name not in bucket:
            fail("table missing")
        del bucket[name]
        save()
        return True
    found = re.fullmatch(r'ALTER TABLE "([^"]*)"\."([^"]*)" RENAME TO "([^"]*)"', sql)
    if found:
        schema, old, new = found.groups()
        bucket = pg_bucket(flag("--dbname"), schema)
        if old not in bucket:
            fail("table missing")
        if new in bucket:
            fail("rename target")
        bucket[new] = bucket.pop(old)
        save()
        return True
    schema = (state.get("search_path") or ["public"])[0]
    found = re.fullmatch(r'SELECT .+ FROM "([^"]*)" ORDER BY .+', sql)
    if found and "encode(convert_to" in sql and program == "psql":
        table = pg_bucket(flag("--dbname"), schema).get(found.group(1))
        if table is None:
            fail("table missing")
        emit_table_rows(table)
        return True
    found = re.fullmatch(r'CREATE TABLE "([^"]*)" \((.+)\)', sql)
    if found and program == "psql":
        name, body = found.groups()
        bucket = pg_bucket(flag("--dbname"), schema)
        if name in bucket:
            fail("table exists")
        bucket[name] = {"columns": parse_defs(body, '"'), "rows": []}
        save()
        return True
    found = re.fullmatch(r'INSERT INTO "([^"]*)" \((.+)\) VALUES (.+)', sql)
    if found and program == "psql":
        note_insert(sql)
        name, _cols, body = found.groups()
        table = pg_bucket(flag("--dbname"), schema).get(name)
        if table is None:
            fail("table missing")
        table["rows"].extend(rows_of(body, parse_postgres_token))
        save()
        return True
    found = re.fullmatch(r'DROP TABLE "([^"]*)"', sql)
    if found and program == "psql":
        name = found.group(1)
        bucket = pg_bucket(flag("--dbname"), schema)
        if name not in bucket:
            fail("table missing")
        del bucket[name]
        save()
        return True
    found = re.fullmatch(r'ALTER TABLE "([^"]*)" RENAME TO "([^"]*)"', sql)
    if found and program == "psql":
        old, new = found.groups()
        bucket = pg_bucket(flag("--dbname"), schema)
        if old not in bucket:
            fail("table missing")
        if new in bucket:
            fail("rename target")
        bucket[new] = bucket.pop(old)
        save()
        return True
    return False

def dispatch(sql):
    record = {
        "program": program,
        "argv": argv,
        "stdin": sql,
        "password_matches": password == expected,
        "password_in_argv": bool(expected) and any(expected in arg for arg in argv),
        "pid": os.getpid(),
    }
    with (here / "record").open("a") as handle:
        handle.write(json.dumps(record) + "\n")
    if handle_snapshot(sql):
        return
    if program == "mysql":
        databases = state.setdefault("mysql_databases", [])
        roles = state.setdefault("mysql_roles", {})
        grants = state.setdefault("mysql_grants", {})
        found = re.fullmatch(r"SELECT SCHEMA_NAME FROM information_schema\.SCHEMATA WHERE SCHEMA_NAME = '([^']*)'", sql)
        if found:
            name = found.group(1)
            if name in databases:
                sys.stdout.write(name + "\n")
            sys.exit(0)
        found = re.fullmatch(r"CREATE DATABASE `([^`]*)`", sql)
        if found:
            name = found.group(1)
            if name in databases:
                fail("database exists")
            databases.append(name)
            save()
            sys.exit(0)
        found = re.fullmatch(r"DROP DATABASE `([^`]*)`", sql)
        if found:
            name = found.group(1)
            if name not in databases:
                fail("database missing")
            databases.remove(name)
            save()
            sys.exit(0)
        credentials = state.setdefault("mysql_credentials", {})
        account_query = "SELECT account_locked, IF(authentication_string = '', 'N', 'Y') FROM mysql.user WHERE User = '"
        if sql.startswith(account_query) and sql.endswith("' AND Host = '%'"):
            name = sql[len(account_query):-len("' AND Host = '%'")]
            locked = roles.get(name)
            if locked is not None:
                marker = "Y" if credentials.get(name) else "N"
                sys.stdout.write(locked + "\t" + marker + "\n")
            sys.exit(0)
        if sql.startswith("CREATE USER '") and sql.endswith("'@'%' ACCOUNT LOCK"):
            name = sql[len("CREATE USER '"):-len("'@'%' ACCOUNT LOCK")]
            if not ident(name):
                fail("role")
            if name in roles:
                fail("role exists")
            credentials.pop(name, None)
            roles[name] = "Y"
            save()
            sys.exit(0)
        identified = "'@'%' IDENTIFIED BY "
        if sql.startswith("ALTER USER '") and identified in sql and sql.endswith(" ACCOUNT LOCK"):
            name = sql[len("ALTER USER '"):sql.index(identified)]
            quoted = sql[sql.index(identified) + len(identified):-len(" ACCOUNT LOCK")]
            parsed = unquote(quoted)
            if not ident(name) or parsed is None or parsed[1] != "":
                fail("credential")
            secret = parsed[0]
            if name not in roles or secret == "":
                fail("credential")
            if state.get("mysql_credential_failures", 0):
                state["mysql_credential_failures"] -= 1
                save()
                fail(sql)
            credentials[name] = secret
            roles[name] = "Y"
            save()
            sys.exit(0)
        if sql.startswith("ALTER USER '") and sql.endswith("'@'%' ACCOUNT UNLOCK"):
            name = sql[len("ALTER USER '"):-len("'@'%' ACCOUNT UNLOCK")]
            if name not in roles:
                fail("role missing")
            if not credentials.get(name):
                fail("account has no credential")
            if state.get("mysql_unlock_failures", 0):
                state["mysql_unlock_failures"] -= 1
                save()
                fail("unlock refused")
            roles[name] = "N"
            save()
            sys.exit(0)
        found = re.fullmatch(r"DROP USER '([^']*)'@'%'", sql)
        if found:
            name = found.group(1)
            if name not in roles:
                fail("role missing")
            del roles[name]
            credentials.pop(name, None)
            save()
            sys.exit(0)
        if sql == "SHOW GLOBAL VARIABLES WHERE Variable_name = 'partial_revokes'":
            mode = state.get("mysql_partial_revokes", "OFF")
            if mode is not None:
                sys.stdout.write("partial_revokes\t" + mode + "\n")
            sys.exit(0)
        found = re.fullmatch(r"SELECT .+ FROM mysql\.db WHERE User = '([^']*)' AND Host = '%' AND Db = '([^']*)'", sql)
        if found:
            role, database = found.group(1), found.group(2)
            held = grants.get(role + "|" + database, [])
            columns = ["SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "REFERENCES", "INDEX", "ALTER", "CREATE TEMPORARY TABLES", "LOCK TABLES", "EXECUTE", "CREATE VIEW", "SHOW VIEW", "CREATE ROUTINE", "ALTER ROUTINE", "EVENT", "TRIGGER"]
            if role + "|" + database in grants or held:
                sys.stdout.write("\t".join("Y" if privilege in held else "N" for privilege in columns) + "\n")
            sys.exit(0)
        found = re.fullmatch(r"(GRANT|REVOKE) (.+) ON `([^`]*)`\.\* (TO|FROM) '([^']*)'@'%'", sql)
        if found:
            verb, listed, database, direction, role = found.groups()
            if (verb == "GRANT") != (direction == "TO"):
                fail("grant direction")
            key = role + "|" + database
            held = set(grants.get(key, []))
            names = [part.strip() for part in listed.split(",")]
            if verb == "GRANT":
                held.update(names)
            else:
                for part in names:
                    held.discard(part)
            grants[key] = sorted(held)
            save()
            sys.exit(0)
        tables = state.setdefault("mysql_tables", {})
        found = re.fullmatch(r"SELECT table_name FROM information_schema\.tables WHERE table_schema = '([^']*)' AND table_type = 'BASE TABLE' ORDER BY table_name", sql)
        if found:
            for name in sorted(tables.get(found.group(1), {})):
                sys.stdout.write(name + "\n")
            sys.exit(0)
        found = re.fullmatch(r"SELECT CONCAT\(column_name, CHAR\(9\), column_type\) FROM information_schema\.columns WHERE table_schema = '([^']*)' AND table_name = '([^']*)' ORDER BY ordinal_position", sql)
        if found:
            table = tables.get(found.group(1), {}).get(found.group(2))
            if table is None:
                fail("table missing")
            for column in table["columns"]:
                sys.stdout.write(column[0] + "\t" + column[1] + "\n")
            sys.exit(0)
        found = re.fullmatch(r"SELECT CONCAT\(.+\) FROM `([^`]*)`\.`([^`]*)` ORDER BY .+", sql)
        if found:
            table = tables.get(found.group(1), {}).get(found.group(2))
            if table is None:
                fail("table missing")
            for row in table["rows"]:
                sys.stdout.write("\t".join(hex_field(value) for value in row) + "\n")
            sys.exit(0)
        found = re.fullmatch(r"CREATE TABLE IF NOT EXISTS `([^`]*)` \((.+)\)", sql)
        if found:
            name, body = found.group(1), found.group(2)
            bucket = tables.setdefault(flag("--database"), {})
            if name not in bucket:
                columns = []
                for part in body.split(", "):
                    column, kind = part.split(" ", 1)
                    columns.append([column[1:-1], kind])
                bucket[name] = {"columns": columns, "rows": []}
                save()
            sys.exit(0)
        found = re.fullmatch(r"DELETE FROM `([^`]*)`", sql)
        if found:
            table = tables.get(flag("--database"), {}).get(found.group(1))
            if table is None:
                fail("table missing")
            table["rows"] = []
            save()
            sys.exit(0)
        found = re.fullmatch(r"DROP TABLE `([^`]*)`", sql)
        if found:
            bucket = tables.get(flag("--database"), {})
            if found.group(1) not in bucket:
                fail("table missing")
            del bucket[found.group(1)]
            save()
            sys.exit(0)
        found = re.fullmatch(r"INSERT INTO `([^`]*)` \(.+\) VALUES (.+)", sql)
        if found:
            table = tables.get(flag("--database"), {}).get(found.group(1))
            if table is None:
                fail("table missing")
            table["rows"].extend(rows_of(found.group(2), unhex_mysql))
            save()
            sys.exit(0)
        fail("unrecognized mysql: " + sql)

    databases = state.setdefault("pg_databases", {})
    roles = state.setdefault("pg_roles", {})
    grants = state.setdefault("pg_grants", {})
    found = re.fullmatch(r"SELECT pg_catalog\.pg_get_userbyid\(datdba\) FROM pg_catalog\.pg_database WHERE datname = '([^']*)'", sql)
    if found:
        owner = databases.get(found.group(1))
        if owner is not None:
            sys.stdout.write(owner + "\n")
        sys.exit(0)
    found = re.fullmatch(r'CREATE DATABASE "([^"]*)" OWNER "([^"]*)"', sql)
    if found:
        database, owner = found.group(1), found.group(2)
        if database in databases:
            fail("database exists")
        if not ident(owner):
            fail("owner")
        databases[database] = owner
        save()
        sys.exit(0)
    found = re.fullmatch(r'ALTER DATABASE "([^"]*)" OWNER TO "([^"]*)"', sql)
    if found:
        database, owner = found.group(1), found.group(2)
        if database not in databases:
            fail("database missing")
        databases[database] = owner
        save()
        sys.exit(0)
    found = re.fullmatch(r'DROP DATABASE "([^"]*)"', sql)
    if found:
        database = found.group(1)
        if database not in databases:
            fail("database missing")
        del databases[database]
        save()
        sys.exit(0)
    found = re.fullmatch(r"SELECT rolcanlogin, rolsuper, rolcreatedb, rolcreaterole, rolreplication FROM pg_catalog\.pg_roles WHERE rolname = '([^']*)'", sql)
    if found:
        flags = roles.get(found.group(1))
        if flags is not None:
            sys.stdout.write(flags + "\n")
        sys.exit(0)
    found = re.fullmatch(r'(CREATE|ALTER) ROLE "([^"]*)" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION', sql)
    if found:
        verb, role = found.group(1), found.group(2)
        if verb == "CREATE" and role in roles:
            fail("role exists")
        if verb == "ALTER" and role not in roles:
            fail("role missing")
        roles[role] = "t|f|f|f|f"
        save()
        sys.exit(0)
    found = re.fullmatch(r'DROP ROLE "([^"]*)"', sql)
    if found:
        role = found.group(1)
        if role not in roles:
            fail("role missing")
        del roles[role]
        save()
        sys.exit(0)
    found = re.fullmatch(r"SELECT privilege_type FROM pg_catalog\.pg_database AS d CROSS JOIN LATERAL aclexplode\(d\.datacl\) AS x JOIN pg_catalog\.pg_roles AS r ON r\.oid = x\.grantee WHERE d\.datname = '([^']*)' AND r\.rolname = '([^']*)' ORDER BY privilege_type", sql)
    if found:
        database, role = found.group(1), found.group(2)
        for privilege in grants.get(role + "|" + database, []):
            sys.stdout.write(privilege + "\n")
        sys.exit(0)
    found = re.fullmatch(r'(GRANT|REVOKE) (.+) ON DATABASE "([^"]*)" (TO|FROM) "([^"]*)"', sql)
    if found:
        verb, listed, database, direction, role = found.groups()
        if (verb == "GRANT") != (direction == "TO"):
            fail("grant direction")
        key = role + "|" + database
        held = set(grants.get(key, []))
        names = [part.strip() for part in listed.split(",")]
        if verb == "GRANT":
            held.update(names)
        else:
            for part in names:
                held.discard(part)
        grants[key] = sorted(held)
        save()
        sys.exit(0)
    tables = state.setdefault("pg_tables", {})
    found = re.fullmatch(r"SELECT table_name FROM information_schema\.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY table_name", sql)
    if found:
        for name in sorted(tables.get(flag("--dbname"), {})):
            sys.stdout.write(name + "\n")
        sys.exit(0)
    found = re.fullmatch(r"SELECT column_name \|\| chr\(9\) \|\| data_type FROM information_schema\.columns WHERE table_schema = 'public' AND table_name = '([^']*)' ORDER BY ordinal_position", sql)
    if found:
        table = tables.get(flag("--dbname"), {}).get(found.group(1))
        if table is None:
            fail("table missing")
        for column in table["columns"]:
            sys.stdout.write(column[0] + "\t" + column[1] + "\n")
        sys.exit(0)
    found = re.fullmatch(r"SELECT .+ FROM \"([^\"]*)\" ORDER BY .+", sql)
    if found and "encode(convert_to" in sql:
        table = tables.get(flag("--dbname"), {}).get(found.group(1))
        if table is None:
            fail("table missing")
        for row in table["rows"]:
            sys.stdout.write("\t".join(hex_field(value) for value in row) + "\n")
        sys.exit(0)
    found = re.fullmatch(r'CREATE TABLE IF NOT EXISTS "([^"]*)" \((.+)\)', sql)
    if found:
        name, body = found.group(1), found.group(2)
        bucket = tables.setdefault(flag("--dbname"), {})
        if name not in bucket:
            columns = []
            for part in body.split(", "):
                column, kind = part.split(" ", 1)
                columns.append([column[1:-1], kind])
            bucket[name] = {"columns": columns, "rows": []}
            save()
        sys.exit(0)
    found = re.fullmatch(r'DELETE FROM "([^"]*)"', sql)
    if found:
        table = tables.get(flag("--dbname"), {}).get(found.group(1))
        if table is None:
            fail("table missing")
        table["rows"] = []
        save()
        sys.exit(0)
    found = re.fullmatch(r'DROP TABLE "([^"]*)"', sql)
    if found:
        bucket = tables.get(flag("--dbname"), {})
        if found.group(1) not in bucket:
            fail("table missing")
        del bucket[found.group(1)]
        save()
        sys.exit(0)
    found = re.fullmatch(r'INSERT INTO "([^"]*)" \(.+\) VALUES (.+)', sql)
    if found:
        table = tables.get(flag("--dbname"), {}).get(found.group(1))
        if table is None:
            fail("table missing")
        table["rows"].extend(rows_of(found.group(2), unhex_postgres))
        save()
        sys.exit(0)
    fail("unrecognized psql: " + sql)

def reject_old_psql_verbosity():
    if program != "psql":
        return
    for index, arg in enumerate(argv):
        value = ""
        if arg.startswith("--pset="):
            value = arg.split("=", 1)[1]
        elif arg == "--pset" and index + 1 < len(argv):
            value = argv[index + 1]
        if value.startswith("verbosity"):
            fail("psql: error: unknown option: verbosity")

import atexit
def mark_drift():
    if first_drift:
        seen.write_text("1")
atexit.register(mark_drift)
reject_old_psql_verbosity()

while True:
    line = sys.stdin.readline()
    if line == "":
        break
    statement = line.strip()
    if statement.endswith(";"):
        statement = statement[:-1].strip()
    if statement:
        dispatch(statement)
        sys.stdout.flush()
"#;

pub(crate) struct Call {
    pub(crate) program: String,
    pub(crate) argv: Vec<String>,
    pub(crate) stdin: String,
    pub(crate) password_matches: bool,
    pub(crate) password_in_argv: bool,
    pub(crate) pid: u64,
}

pub(crate) struct World {
    _lock: MutexGuard<'static, ()>,
    pub(crate) dir: PathBuf,
    saved: Option<String>,
}

impl World {
    pub(crate) fn calls(&self) -> Vec<Call> {
        let text = fs::read_to_string(self.dir.join("record")).unwrap_or_default();
        text.lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let value: Value = serde_json::from_str(line).expect("a record");
                Call {
                    program: value["program"]
                        .as_str()
                        .expect("the fake recorded it")
                        .to_owned(),
                    argv: value["argv"]
                        .as_array()
                        .expect("the fake recorded it")
                        .iter()
                        .map(|item| item.as_str().expect("the fake recorded it").to_owned())
                        .collect(),
                    stdin: value["stdin"]
                        .as_str()
                        .expect("the fake recorded it")
                        .to_owned(),
                    password_matches: value["password_matches"]
                        .as_bool()
                        .expect("the fake recorded it"),
                    password_in_argv: value["password_in_argv"]
                        .as_bool()
                        .expect("the fake recorded it"),
                    pid: value["pid"].as_u64().expect("the fake recorded it"),
                }
            })
            .collect()
    }

    pub(crate) fn state(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.dir.join("state.json")).expect("state"))
            .expect("json")
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            if saved.is_empty() {
                std::env::remove_var("PATH");
            } else {
                std::env::set_var("PATH", saved);
            }
        }
    }
}

pub(crate) fn world(state: &Value) -> World {
    let lock = PATH_LOCK.lock().expect("path lock");
    let dir =
        std::env::temp_dir().join(format!("orbit-db-fake-{}-{}", std::process::id(), unique()));
    fs::create_dir_all(&dir).expect("dir");
    let bin = dir.join("bin");
    fs::create_dir(&bin).expect("bin");
    for name in ["mysql", "psql"] {
        let path = bin.join(name);
        fs::write(&path, FAKE).expect("fake");
        let mut mode = fs::metadata(&path).expect("meta").permissions();
        mode.set_mode(0o755);
        fs::set_permissions(&path, mode).expect("chmod");
    }
    fs::write(bin.join("password"), "s3cret-value").expect("password");
    fs::write(
        bin.join("state.json"),
        serde_json::to_string(&state).expect("state"),
    )
    .expect("state");
    let saved = std::env::var("PATH").ok();
    let joined = match &saved {
        Some(path) if !path.is_empty() => format!("{}:{}", bin.display(), path),
        _ => bin.display().to_string(),
    };
    std::env::set_var("PATH", joined);
    World {
        _lock: lock,
        dir: bin,
        saved,
    }
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn system() -> NodeSystem {
    NodeSystem::new(std::env::temp_dir())
}

pub(crate) fn password(world: &World) -> String {
    world.dir.join("password").display().to_string()
}

pub(crate) fn write_secret(world: &World, name: &str, text: &str) -> String {
    let path = world.dir.join(name);
    fs::write(&path, text).expect("secret");
    path.display().to_string()
}

fn role_order(world: &World, role: &str, state: &str, secret: &str) -> Value {
    let mut order = json!({
        "host": "127.0.0.1", "port": 3306, "user": "root", "password_file": password(world),
        "catalog": "mysql", "role": role, "state": state
    });
    if state == "present" {
        order["credential_file"] = json!(write_secret(world, "credential", secret));
    }
    order
}

pub(crate) fn fifo(world: &World) -> String {
    let path = world.dir.join("fifo");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .expect("fifo");
    path.display().to_string()
}

pub(crate) fn assert_refused_before_client(
    world: &World,
    code: &str,
    run: impl FnOnce() -> Result<u32, crate::Failure> + Send + 'static,
) {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(run());
    });
    let error = receiver
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("the password file is refused before a client starts")
        .expect_err("a fifo password file is refused");
    assert_eq!(error.code, code);
    assert!(world.calls().is_empty(), "no client runs");
}

fn mysql(world: &World, database: &str, state: &str) -> Value {
    json!({
        "host": "127.0.0.1",
        "port": 3306,
        "user": "root",
        "password_file": password(world),
        "catalog": "mysql",
        "database": database,
        "state": state
    })
}

fn assert_client(call: &Call, program: &str) {
    assert_eq!(call.program, program);
    assert!(
        call.password_matches,
        "the password file reached {}",
        call.program
    );
    assert!(!call.password_in_argv, "the password reached argv");
    assert!(call.argv.iter().all(|arg| !arg.contains("s3cret-value")));
}

fn assert_mysql_flags(call: &Call, catalog: &str) {
    assert_client(call, "mysql");
    assert_eq!(
        call.argv,
        vec![
            "--no-defaults",
            "--skip-commands",
            "--skip-system-command",
            "--protocol=TCP",
            "--host",
            "127.0.0.1",
            "--port",
            "3306",
            "--user",
            "root",
            "--database",
            catalog,
            "--batch",
            "--skip-column-names",
        ]
    );
}

fn neighbor_untouched(state: &Value) {
    assert!(
        state["mysql_databases"]
            .as_array()
            .expect("the fake recorded it")
            .iter()
            .any(|item| item == "other"),
        "the neighbor database stays"
    );
    assert_eq!(state["mysql_roles"]["other"], "N");
    assert_eq!(state["mysql_grants"]["other|otherdb"][0], "SELECT");
}

#[test]
fn mysql_creates_a_database_and_a_grant_and_a_repeat_changes_nothing() {
    let world = world(
        &json!({"mysql_databases": ["other"], "mysql_roles": {"app": "N", "other": "N"}, "mysql_grants": {"other|otherdb": ["SELECT"]}}),
    );
    let system = system();
    let database = mysql(&world, "app", "present");
    assert_eq!(
        mysql_database_ensure(&system, &database).expect("create"),
        1
    );
    assert_eq!(
        mysql_database_ensure(&system, &database).expect("replay"),
        0
    );
    let mut grant = mysql(&world, "app", "present");
    grant["role"] = json!("app");
    grant["privileges"] = json!(["INSERT", "SELECT"]);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("grant"), 1);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("replay"), 0);
    let calls = world.calls();
    assert!(calls
        .iter()
        .all(|call| call.stdin.contains("app") && !call.stdin.contains("other")));
    assert_mysql_flags(&calls[0], "mysql");
    let state = world.state();
    assert!(state["mysql_databases"]
        .as_array()
        .expect("the fake recorded it")
        .iter()
        .any(|item| item == "app"));
    assert_eq!(
        state["mysql_grants"]["app|app"]
            .as_array()
            .expect("the fake recorded it")
            .iter()
            .map(|item| item.as_str().expect("the fake recorded it"))
            .collect::<Vec<_>>(),
        vec!["INSERT", "SELECT"]
    );
    neighbor_untouched(&state);
}

#[test]
fn mysql_corrects_a_locked_role_and_a_wider_grant() {
    let world = world(
        &json!({"mysql_roles": {"app": "Y", "other": "N"}, "mysql_grants": {"app|app": ["DELETE", "SELECT"], "other|otherdb": ["SELECT"]}}),
    );
    let system = system();
    let role = role_order(&world, "app", "present", "role-secret");
    assert_eq!(mysql_role_ensure(&system, &role).expect("unlock"), 1);
    assert_eq!(mysql_role_ensure(&system, &role).expect("replay"), 0);
    let mut grant = mysql(&world, "app", "present");
    grant["role"] = json!("app");
    grant["privileges"] = json!(["SELECT"]);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("narrow"), 1);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("replay"), 0);
    let calls = world.calls();
    assert!(calls.iter().any(|call| {
        call.stdin
            .starts_with("ALTER USER 'app'@'%' IDENTIFIED BY ")
            && call.stdin.ends_with("ACCOUNT LOCK")
    }));
    assert!(calls
        .iter()
        .any(|call| call.stdin == "ALTER USER 'app'@'%' ACCOUNT UNLOCK"));
    assert!(calls
        .iter()
        .any(|call| call.stdin == "REVOKE DELETE ON `app`.* FROM 'app'@'%'"));
    assert!(calls.iter().all(|call| !call.stdin.contains("other")));
    let state = world.state();
    assert_eq!(state["mysql_roles"]["app"], "N");
    assert_eq!(state["mysql_credentials"]["app"], "role-secret");
    assert_eq!(
        state["mysql_grants"]["app|app"]
            .as_array()
            .expect("the fake recorded it"),
        &vec![json!("SELECT")]
    );
    assert_eq!(state["mysql_roles"]["other"], "N");
    assert_eq!(state["mysql_grants"]["other|otherdb"][0], "SELECT");
}

#[test]
fn mysql_drops_and_revokes_only_the_named_object() {
    let world = world(&json!({
        "mysql_databases": ["app", "other"],
        "mysql_roles": {"app": "N", "other": "N"},
        "mysql_grants": {"app|app": ["SELECT", "INSERT"], "other|otherdb": ["SELECT"]}
    }));
    let system = system();
    let mut grant = mysql(&world, "app", "absent");
    grant["role"] = json!("app");
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("revoke"), 1);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("replay"), 0);
    assert_eq!(
        mysql_database_ensure(&system, &mysql(&world, "app", "absent")).expect("drop database"),
        1
    );
    let role = json!({
        "host": "127.0.0.1", "port": 3306, "user": "root", "password_file": password(&world),
        "catalog": "mysql", "role": "app", "state": "absent"
    });
    assert_eq!(mysql_role_ensure(&system, &role).expect("drop role"), 1);
    assert_eq!(mysql_role_ensure(&system, &role).expect("replay"), 0);
    let calls = world.calls();
    assert!(calls
        .iter()
        .any(|call| call.stdin == "REVOKE SELECT, INSERT ON `app`.* FROM 'app'@'%'"));
    assert!(calls.iter().any(|call| call.stdin == "DROP DATABASE `app`"));
    assert!(calls.iter().any(|call| call.stdin == "DROP USER 'app'@'%'"));
    assert!(calls.iter().all(|call| !call.stdin.contains("other")));
    let state = world.state();
    assert!(!state["mysql_databases"]
        .as_array()
        .expect("the fake recorded it")
        .iter()
        .any(|item| item == "app"));
    assert!(state["mysql_roles"].get("app").is_none());
    assert_eq!(
        state["mysql_grants"]["app|app"]
            .as_array()
            .expect("the fake recorded it")
            .len(),
        0
    );
    neighbor_untouched(&state);
}

#[test]
fn mysql_refuses_a_name_that_is_not_one_identifier_and_runs_nothing() {
    let world = world(&json!({}));
    let system = system();
    for database in ["app-db", "app.db", "\"app\"", "1app", "app;drop", ""] {
        let error = mysql_database_ensure(&system, &mysql(&world, database, "present"))
            .expect_err("refused");
        assert_eq!(error.code, "host.input_invalid");
    }
    let mut order = mysql(&world, "app", "present");
    order["privileges"] = json!(["SELECT"]);
    order["role"] = json!("app db");
    let error = mysql_grant_ensure(&system, &order).expect_err("role");
    assert_eq!(error.code, "host.input_invalid");
    assert!(world.calls().is_empty());
}

#[test]
fn mysql_refuses_a_password_file_that_is_a_link_before_the_client_starts() {
    let world = world(&json!({}));
    let system = system();
    let link = world.dir.join("link");
    std::os::unix::fs::symlink(world.dir.join("password"), &link).expect("link");
    let mut order = mysql(&world, "app", "present");
    order["password_file"] = json!(link.display().to_string());
    let error = mysql_database_ensure(&system, &order).expect_err("link");
    assert_eq!(error.code, "mysql.password_unreadable");
    assert!(world.calls().is_empty());
}

#[test]
fn mysql_refuses_a_fifo_password_file_before_the_client_starts() {
    let world = world(&json!({}));
    let system = system();
    let mut order = mysql(&world, "app", "present");
    order["password_file"] = json!(fifo(&world));
    assert_refused_before_client(&world, "mysql.password_unreadable", move || {
        mysql_database_ensure(&system, &order)
    });
}

#[test]
fn mysql_refuses_a_fifo_credential_file_before_the_client_starts() {
    let world = world(&json!({}));
    let system = system();
    let mut order = role_order(&world, "app", "present", "role-secret");
    order["credential_file"] = json!(fifo(&world));
    assert_refused_before_client(&world, "mysql.password_unreadable", move || {
        mysql_role_ensure(&system, &order)
    });
}

#[test]
fn mysql_keeps_a_new_account_locked_when_credential_provisioning_fails_and_a_retry_unlocks_it() {
    let world = world(&json!({
        "mysql_credential_failures": 1,
        "mysql_unlock_failures": 1,
        "mysql_roles": {"other": "N"},
        "mysql_credentials": {"other": "kept"}
    }));
    let system = system();
    let secret = "p'a\\b";
    let role = role_order(&world, "app", "present", secret);
    let error = mysql_role_ensure(&system, &role).expect_err("credential");
    assert_eq!(error.code, "mysql.ensure_failed");
    assert!(error.detail.contains("[redacted]"));
    assert!(!error.detail.contains(secret));
    assert!(!error.detail.contains("p''a\\\\b"));
    let state = world.state();
    assert_eq!(state["mysql_roles"]["app"], "Y");
    assert!(state["mysql_credentials"].get("app").is_none());
    assert_eq!(state["mysql_roles"]["other"], "N");
    let failed: Vec<_> = world.calls();
    assert!(failed
        .iter()
        .any(|call| call.stdin == "CREATE USER 'app'@'%' ACCOUNT LOCK"));
    assert!(failed
        .iter()
        .all(|call| !call.stdin.contains("ACCOUNT UNLOCK")));
    assert!(failed.iter().all(|call| !call.password_in_argv));

    let error = mysql_role_ensure(&system, &role).expect_err("unlock");
    assert_eq!(error.code, "mysql.ensure_failed");
    let state = world.state();
    assert_eq!(state["mysql_roles"]["app"], "Y");
    assert_eq!(state["mysql_credentials"]["app"], secret);
    assert!(world
        .calls()
        .iter()
        .any(|call| call.stdin == "ALTER USER 'app'@'%' ACCOUNT UNLOCK"));

    assert_eq!(mysql_role_ensure(&system, &role).expect("retry"), 1);
    let state = world.state();
    assert_eq!(state["mysql_roles"]["app"], "N");
    assert_eq!(state["mysql_credentials"]["app"], secret);
    assert_eq!(state["mysql_roles"]["other"], "N");
    assert_eq!(state["mysql_credentials"]["other"], "kept");
    assert_eq!(mysql_role_ensure(&system, &role).expect("replay"), 0);
    assert!(world
        .calls()
        .iter()
        .all(|call| !call.password_in_argv && !call.argv.iter().any(|arg| arg.contains(secret))));
}

/// Matches a `mysql.db.Db` pattern against a schema name under `partial_revokes=OFF` wildcard semantics.
fn mysql_wildcard_matches(pattern: &str, schema: &str) -> bool {
    fn step(pattern: &[u8], schema: &[u8]) -> bool {
        match pattern.first() {
            None => schema.is_empty(),
            Some(b'\\') => match (pattern.get(1), schema.first()) {
                (Some(escaped), Some(actual)) if escaped == actual => {
                    step(&pattern[2..], &schema[1..])
                }
                _ => false,
            },
            Some(b'_') => !schema.is_empty() && step(&pattern[1..], &schema[1..]),
            Some(b'%') => {
                step(&pattern[1..], schema) || (!schema.is_empty() && step(pattern, &schema[1..]))
            }
            Some(literal) => schema.first() == Some(literal) && step(&pattern[1..], &schema[1..]),
        }
    }
    step(pattern.as_bytes(), schema.as_bytes())
}

#[derive(Clone, Copy)]
enum GrantMatch {
    Literal,
    Wildcard,
}

/// Evaluates the privileges `role` holds on `database` from `mysql.db` rows in `state`.
fn effective_mysql_privileges(
    state: &Value,
    role: &str,
    database: &str,
    matching: GrantMatch,
) -> Vec<String> {
    let mut granted = BTreeSet::new();
    let Some(entries) = state["mysql_grants"].as_object() else {
        return Vec::new();
    };
    for (key, value) in entries {
        let Some((entry_role, pattern)) = key.split_once('|') else {
            continue;
        };
        if entry_role != role {
            continue;
        }
        let matches = match matching {
            GrantMatch::Literal => pattern == database,
            GrantMatch::Wildcard => mysql_wildcard_matches(pattern, database),
        };
        if matches {
            if let Some(items) = value.as_array() {
                for item in items {
                    if let Some(privilege) = item.as_str() {
                        granted.insert(privilege.to_owned());
                    }
                }
            }
        }
    }
    granted.into_iter().collect()
}

#[test]
fn mysql_escape_grant_database_escapes_underscore_and_percent() {
    assert_eq!(escape_grant_database("app"), "app");
    assert_eq!(escape_grant_database("app_db"), r"app\_db");
    assert_eq!(escape_grant_database("my_app_db"), r"my\_app\_db");
    assert_eq!(escape_grant_database("app%db"), r"app\%db");
    assert_eq!(escape_grant_database("a_b%c"), r"a\_b\%c");
}

#[test]
fn mysql_escapes_grant_wildcards_for_underscore_database_and_leaves_neighbor_untouched() {
    let world = world(&json!({
        "mysql_databases": ["app_db", "app1db"],
        "mysql_roles": {"app": "N"},
        "mysql_grants": {"app|app1db": ["DELETE", "SELECT"]}
    }));
    let system = system();
    let mut grant = mysql(&world, "app_db", "present");
    grant["role"] = json!("app");
    grant["privileges"] = json!(["INSERT", "SELECT"]);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("grant"), 1);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("replay"), 0);

    let state = world.state();
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app_db", GrantMatch::Wildcard),
        vec!["INSERT", "SELECT"]
    );
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app1db", GrantMatch::Wildcard),
        vec!["DELETE", "SELECT"]
    );

    grant["privileges"] = json!(["SELECT"]);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("narrow"), 1);
    assert_eq!(
        mysql_grant_ensure(&system, &grant).expect("narrow replay"),
        0
    );

    let state = world.state();
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app_db", GrantMatch::Wildcard),
        vec!["SELECT"]
    );
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app1db", GrantMatch::Wildcard),
        vec!["DELETE", "SELECT"]
    );

    let mut revoke = mysql(&world, "app_db", "absent");
    revoke["role"] = json!("app");
    assert_eq!(mysql_grant_ensure(&system, &revoke).expect("revoke"), 1);
    assert_eq!(
        mysql_grant_ensure(&system, &revoke).expect("revoke replay"),
        0
    );

    let state = world.state();
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app_db", GrantMatch::Wildcard),
        Vec::<String>::new()
    );
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app1db", GrantMatch::Wildcard),
        vec!["DELETE", "SELECT"]
    );

    let calls = world.calls();
    assert!(calls
        .iter()
        .any(|call| call.stdin == "SHOW GLOBAL VARIABLES WHERE Variable_name = 'partial_revokes'"));
    assert!(calls
        .iter()
        .any(|call| call.stdin == r"GRANT SELECT, INSERT ON `app\_db`.* TO 'app'@'%'"));
    assert!(calls
        .iter()
        .any(|call| call.stdin == r"REVOKE INSERT ON `app\_db`.* FROM 'app'@'%'"));
    assert!(calls
        .iter()
        .any(|call| call.stdin == r"REVOKE SELECT ON `app\_db`.* FROM 'app'@'%'"));
    assert!(calls
        .iter()
        .all(|call| !call.stdin.contains("`app_db`") && !call.stdin.contains("app1db")));
}

#[test]
fn mysql_uses_literal_grant_target_when_partial_revokes_is_on() {
    let world = world(&json!({
        "mysql_partial_revokes": "ON",
        "mysql_databases": ["app_db", "app1db"],
        "mysql_roles": {"app": "N"},
        "mysql_grants": {"app|app1db": ["DELETE", "SELECT"]}
    }));
    let system = system();
    let mut grant = mysql(&world, "app_db", "present");
    grant["role"] = json!("app");
    grant["privileges"] = json!(["INSERT", "SELECT"]);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("grant"), 1);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("replay"), 0);

    let state = world.state();
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app_db", GrantMatch::Literal),
        vec!["INSERT", "SELECT"]
    );
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app1db", GrantMatch::Literal),
        vec!["DELETE", "SELECT"]
    );

    let mut revoke = mysql(&world, "app_db", "absent");
    revoke["role"] = json!("app");
    assert_eq!(mysql_grant_ensure(&system, &revoke).expect("revoke"), 1);
    assert_eq!(
        mysql_grant_ensure(&system, &revoke).expect("revoke replay"),
        0
    );

    let state = world.state();
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app_db", GrantMatch::Literal),
        Vec::<String>::new()
    );
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app1db", GrantMatch::Literal),
        vec!["DELETE", "SELECT"]
    );

    let calls = world.calls();
    assert!(calls
        .iter()
        .any(|call| call.stdin == "GRANT SELECT, INSERT ON `app_db`.* TO 'app'@'%'"));
    assert!(calls
        .iter()
        .any(|call| call.stdin == "REVOKE SELECT, INSERT ON `app_db`.* FROM 'app'@'%'"));
    assert!(calls
        .iter()
        .all(|call| !call.stdin.contains(r"app\_db") && !call.stdin.contains("app1db")));
}

#[test]
fn mysql_escapes_grant_wildcards_when_partial_revokes_variable_is_absent() {
    let world = world(&json!({
        "mysql_partial_revokes": null,
        "mysql_databases": ["app_db", "app1db"],
        "mysql_roles": {"app": "N"},
        "mysql_grants": {"app|app1db": ["DELETE"]}
    }));
    let system = system();
    let mut grant = mysql(&world, "app_db", "present");
    grant["role"] = json!("app");
    grant["privileges"] = json!(["SELECT"]);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("grant"), 1);
    assert_eq!(mysql_grant_ensure(&system, &grant).expect("replay"), 0);

    let state = world.state();
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app_db", GrantMatch::Wildcard),
        vec!["SELECT"]
    );
    assert_eq!(
        effective_mysql_privileges(&state, "app", "app1db", GrantMatch::Wildcard),
        vec!["DELETE"]
    );
    let calls = world.calls();
    assert!(calls
        .iter()
        .any(|call| call.stdin == r"GRANT SELECT ON `app\_db`.* TO 'app'@'%'"));
}

fn tables() -> Value {
    json!({
        "app": {"widgets": {"columns": [["id", "int"], ["name", "text"]], "rows": [["1", "a"], ["2", null]]}},
        "other": {"kept": {"columns": [["id", "int"]], "rows": [["9"]]}}
    })
}

fn dump_order(world: &World, database: &str) -> Value {
    json!({
        "host": "127.0.0.1", "port": 3306, "user": "root", "password_file": password(world),
        "catalog": "mysql", "server": "db", "connection": "db-app", "database": database,
        "path": world.dir.join("app.snap").display().to_string()
    })
}

#[test]
fn mysql_dumps_a_stable_digest_and_restores_the_named_database() {
    let world = world(&json!({"mysql_tables": tables()}));
    let system = system();
    let before = world.state();
    let order = dump_order(&world, "app");
    let dumped = mysql_dump(&system, &order).expect("dump");
    let path = world.dir.join("app.snap");
    let bytes = fs::read(&path).expect("snapshot");
    assert_eq!(dumped.sha256, crate::sha256(&bytes));
    assert_eq!(dumped.bytes, u64::try_from(bytes.len()).expect("size"));
    assert_eq!(dumped.changes, 1);
    assert_eq!(mysql_dump(&system, &order).expect("repeat").changes, 0);
    assert!(world.calls().iter().all(|call| {
        assert_client(call, "mysql");
        !call.stdin.contains("INSERT")
            && !call.stdin.contains("DELETE")
            && !call.stdin.contains("DROP")
            && !call.stdin.contains("other")
    }));
    assert_eq!(world.state()["mysql_tables"], before["mysql_tables"]);
    let mut mismatch = order.clone();
    mismatch["source"] = json!("app");
    mismatch["sha256"] = json!("0".repeat(64));
    let calls = world.calls().len();
    let error = mysql_restore(&system, &mismatch).expect_err("digest");
    assert_eq!(error.code, "mysql.digest_mismatch");
    assert_eq!(world.calls().len(), calls);
    fs::write(world.dir.join("bad.snap"), b"not a snapshot\n").expect("bad");
    let mut corrupt = order.clone();
    corrupt["source"] = json!("app");
    corrupt["path"] = json!(world.dir.join("bad.snap").display().to_string());
    corrupt["sha256"] = json!(crate::sha256(b"not a snapshot\n"));
    let error = mysql_restore(&system, &corrupt).expect_err("corrupt");
    assert_eq!(error.code, "mysql.artifact_corrupt");
    assert_eq!(world.calls().len(), calls);
    let mut restore = order;
    restore["database"] = json!("copy");
    restore["source"] = json!("app");
    restore["sha256"] = json!(dumped.sha256);
    assert_eq!(mysql_restore(&system, &restore).expect("restore"), 1);
    assert_eq!(mysql_restore(&system, &restore).expect("retry"), 0);
    let state = world.state();
    let restored = &state["mysql_tables"]["copy"]["widgets"];
    assert_eq!(
        restored["rows"],
        before["mysql_tables"]["app"]["widgets"]["rows"]
    );
    assert_eq!(restored["columns"][0], json!(["id", "int"]));
    assert_eq!(restored["columns"][1][0], "name");
    assert_eq!(restored["columns"][1][1], "text");
    assert_eq!(restored["columns"][1][2]["collation"], "utf8mb4_0900_ai_ci");
    assert_eq!(restored["collation"], "utf8mb4_0900_ai_ci");
    assert_eq!(state["mysql_tables"]["app"], before["mysql_tables"]["app"]);
    assert_eq!(
        state["mysql_tables"]["other"],
        before["mysql_tables"]["other"]
    );
    assert!(world
        .calls()
        .iter()
        .all(|call| !call.stdin.contains("other") && !call.stdin.contains("`kept`")));
}

const MARKER: &str = "ROWMARKER9f3a";

pub(crate) fn put_state(world: &World, state: &Value) {
    fs::write(
        world.dir.join("state.json"),
        serde_json::to_string(state).expect("state"),
    )
    .expect("state");
}

pub(crate) fn assert_row_text_stays_out(world: &World, error: &crate::Failure, action: &str) {
    let log_line = format!("{action} op failed: {} {}", error.code, error.detail);
    assert!(!error.code.contains(MARKER), "{}", error.code);
    assert!(!log_line.contains(MARKER), "{log_line}");
    assert!(!error.detail.contains("INSERT"), "{}", error.detail);
    assert!(error.detail.contains("SQLSTATE 45000"), "{}", error.detail);
    let stderr = fs::read_to_string(world.dir.join("client-error")).expect("stderr");
    assert!(stderr.contains(MARKER), "{stderr}");
}

fn restore_mysql(world: &World, database: &str, source: &str, sha: &str) -> Value {
    let mut order = dump_order(world, database);
    order["source"] = json!(source);
    order["sha256"] = json!(sha);
    order
}

#[test]
fn mysql_round_trips_null_empty_and_escaped_text() {
    let rows = json!([["", null], ["a\tb\\c\nd", ""], [null, ""]]);
    let world = world(&json!({
        "mysql_tables": {"app": {"widgets": {"columns": [["left", "text"], ["right", "text"]], "rows": rows}}}
    }));
    let system = system();
    let dumped = mysql_dump(&system, &dump_order(&world, "app")).expect("dump");
    assert!(world
        .calls()
        .iter()
        .any(|call| call.stdin.contains("HEX(CAST")));
    assert!(world
        .calls()
        .iter()
        .all(|call| { !call.stdin.contains("CONCAT") && !call.stdin.contains("CHAR(9)") }));
    let order = restore_mysql(&world, "copy", "app", &dumped.sha256);
    assert_eq!(mysql_restore(&system, &order).expect("restore"), 1);
    assert_eq!(
        world.state()["mysql_tables"]["copy"]["widgets"]["rows"],
        rows
    );
}

#[test]
fn mysql_keeps_zero_rows_an_empty_string_and_null_distinct() {
    let system = system();
    let world = world(&json!({}));
    let mut files = Vec::new();
    for (name, rows) in [
        ("zero", json!([])),
        ("empty", json!([[""]])),
        ("null", json!([[null]])),
    ] {
        put_state(
            &world,
            &json!({"mysql_tables": {"app": {"solo": {"columns": [["note", "text"]], "rows": rows}}}}),
        );
        let mut order = dump_order(&world, "app");
        let path = world.dir.join(format!("{name}.snap"));
        order["path"] = json!(path.display().to_string());
        let dumped = mysql_dump(&system, &order).expect(name);
        let bytes = fs::read(&path).expect(name);
        assert_eq!(dumped.sha256, crate::sha256(&bytes));
        let mut restore = order;
        restore["database"] = json!("copy");
        restore["source"] = json!("app");
        restore["sha256"] = json!(dumped.sha256);
        assert_eq!(mysql_restore(&system, &restore).expect(name), 1);
        assert_eq!(world.state()["mysql_tables"]["copy"]["solo"]["rows"], rows);
        files.push(bytes);
    }
    assert_ne!(files[0], files[1]);
    assert_ne!(files[1], files[2]);
    assert_ne!(files[0], files[2]);
}

#[test]
fn mysql_dump_reads_one_consistent_snapshot() {
    let world = world(&json!({
        "drift": true,
        "mysql_tables": {
            "app": {
                "parent": {"columns": [["id", "int"]], "rows": [["1"]]},
                "child": {"columns": [["id", "int"], ["parent_id", "int"]], "rows": [["1", "1"]]}
            }
        }
    }));
    let system = system();
    let dumped = mysql_dump(&system, &dump_order(&world, "app")).expect("dump");
    let calls = world.calls();
    let pid = calls[0].pid;
    assert!(calls.iter().all(|call| call.pid == pid));
    let state = world.state();
    assert_eq!(
        state["mysql_tables"]["app"]["parent"]["rows"],
        json!([["1"]])
    );
    assert_eq!(
        state["mysql_tables"]["app"]["child"]["rows"],
        json!([["1", "1"]])
    );
    let order = restore_mysql(&world, "copy", "app", &dumped.sha256);
    assert_eq!(mysql_restore(&system, &order).expect("restore"), 1);
    let state = world.state();
    assert_eq!(
        state["mysql_tables"]["copy"]["parent"]["rows"],
        json!([["1"]])
    );
    assert_eq!(
        state["mysql_tables"]["copy"]["child"]["rows"],
        json!([["1", "1"]])
    );
}

#[test]
fn mysql_restore_refuses_a_different_source_or_engine_before_a_client() {
    let world = world(&json!({"mysql_tables": tables()}));
    let system = system();
    let dumped = mysql_dump(&system, &dump_order(&world, "app")).expect("dump");
    let bytes = fs::read(world.dir.join("app.snap")).expect("snapshot");
    let text = String::from_utf8(bytes).expect("text");
    assert!(text.starts_with("DBSNAP 1\n"));
    assert!(!text.contains("ORBIT"));
    let calls = world.calls().len();
    let wrong = restore_mysql(&world, "copy", "other", &dumped.sha256);
    let error = mysql_restore(&system, &wrong).expect_err("source");
    assert_eq!(error.code, "mysql.source_mismatch");
    assert_eq!(world.calls().len(), calls);
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    assert_eq!(lines[1], "mysql");
    lines[1] = "postgres".to_owned();
    let rewritten = format!("{}\n", lines.join("\n"));
    let path = world.dir.join("engine.snap");
    fs::write(&path, &rewritten).expect("rewrite");
    let mut order = restore_mysql(&world, "copy", "app", &crate::sha256(rewritten.as_bytes()));
    order["path"] = json!(path.display().to_string());
    let error = mysql_restore(&system, &order).expect_err("engine");
    assert_eq!(error.code, "mysql.engine_mismatch");
    assert_eq!(world.calls().len(), calls);
}

#[test]
fn mysql_restore_keeps_the_destination_when_a_later_table_fails() {
    let world = world(&json!({
        "marker": MARKER,
        "mysql_tables": {
            "src": {
                "alpha": {"columns": [["note", "text"]], "rows": [[MARKER]]},
                "beta": {"columns": [["note", "text"]], "rows": [["beta-new"]]}
            },
            "copy": {
                "alpha": {"columns": [["note", "text"]], "rows": [["original-alpha"]]},
                "beta": {"columns": [["note", "text"]], "rows": [["original-beta"]]}
            }
        }
    }));
    let system = system();
    let dumped = mysql_dump(&system, &dump_order(&world, "src")).expect("dump");
    let mut state = world.state();
    state["fail_insert"] = json!(2);
    put_state(&world, &state);
    let order = restore_mysql(&world, "copy", "src", &dumped.sha256);
    let error = mysql_restore(&system, &order).expect_err("insert");
    assert_row_text_stays_out(&world, &error, "mysql.restore");
    let state = world.state();
    assert_eq!(
        state["mysql_tables"]["copy"]["alpha"]["rows"],
        json!([["original-alpha"]])
    );
    assert_eq!(
        state["mysql_tables"]["copy"]["beta"]["rows"],
        json!([["original-beta"]])
    );
    let names: BTreeSet<_> = state["mysql_tables"]["copy"]
        .as_object()
        .expect("tables")
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        names,
        BTreeSet::from(["alpha".to_owned(), "beta".to_owned()])
    );
    let mut state = world.state();
    state.as_object_mut().expect("state").remove("fail_insert");
    put_state(&world, &state);
    assert_eq!(mysql_restore(&system, &order).expect("retry"), 1);
    let state = world.state();
    assert_eq!(
        state["mysql_tables"]["copy"]["alpha"]["rows"],
        json!([[MARKER]])
    );
    assert_eq!(
        state["mysql_tables"]["copy"]["beta"]["rows"],
        json!([["beta-new"]])
    );
    assert_eq!(mysql_restore(&system, &order).expect("repeat"), 0);
}

#[test]
fn mysql_refuses_a_schema_a_snapshot_cannot_restore() {
    let cases = [
        json!({"columns": [["id", "int"]], "rows": [["1"]], "primary_key": true}),
        json!({"columns": [["id", "int"]], "rows": [["1"]], "constraints": 1}),
        json!({"columns": [["id", "int"]], "rows": [["1"]], "indexes": 1}),
        json!({"columns": [["name", "varchar(20)"]], "rows": [["a"]]}),
        json!({"columns": [["id", "int", {"default": "0"}]], "rows": []}),
        json!({"columns": [["id", "int", {"extra": "auto_increment"}]], "rows": []}),
        json!({"columns": [["id", "int"]], "rows": [], "engine": "MyISAM"}),
        json!({"columns": [["id", "int", {"collation": "utf8mb4_bin"}]], "rows": []}),
    ];
    for table in cases {
        let world = world(&json!({"mysql_tables": {"app": {"widgets": table}}}));
        let system = system();
        let error = mysql_dump(&system, &dump_order(&world, "app")).expect_err("schema");
        assert_eq!(error.code, "mysql.schema_unsupported", "{table}");
        assert!(!world.dir.join("app.snap").exists(), "{table}");
    }
}

#[test]
fn mysql_restore_keeps_a_collation_the_server_default_would_drop() {
    let world = world(&json!({
        "mysql_collation": "utf8mb4_0900_ai_ci",
        "mysql_server_collation": "utf8mb4_general_ci",
        "mysql_tables": {"app": {"widgets": {
            "collation": "utf8mb4_unicode_ci",
            "columns": [
                ["note", "text", {"collation": "utf8mb4_bin"}],
                ["id", "int"]
            ],
            "rows": [["a", "1"]]
        }}}
    }));
    let system = system();
    let dumped = mysql_dump(&system, &dump_order(&world, "app")).expect("dump");
    let text = fs::read_to_string(world.dir.join("app.snap")).expect("snapshot");
    assert!(text.contains("utf8mb4_unicode_ci"));
    assert!(text.contains("utf8mb4_bin"));
    let order = restore_mysql(&world, "copy", "app", &dumped.sha256);
    assert_eq!(mysql_restore(&system, &order).expect("restore"), 1);
    let created: Vec<_> = world
        .calls()
        .iter()
        .filter(|call| call.stdin.starts_with("CREATE TABLE"))
        .map(|call| call.stdin.clone())
        .collect();
    assert!(created
        .iter()
        .any(|sql| sql.contains("COLLATE=utf8mb4_unicode_ci")));
    assert!(created
        .iter()
        .any(|sql| sql.contains("COLLATE utf8mb4_bin")));
    assert!(created
        .iter()
        .all(|sql| !sql.contains("utf8mb4_general_ci")));
    let state = world.state();
    let table = &state["mysql_tables"]["copy"]["widgets"];
    assert_eq!(table["collation"], "utf8mb4_unicode_ci");
    assert_eq!(table["columns"][0][2]["collation"], "utf8mb4_bin");
    assert_eq!(table["rows"], json!([["a", "1"]]));
    assert_eq!(mysql_restore(&system, &order).expect("repeat"), 0);
    let mut state = world.state();
    state["mysql_tables"]["copy"]["widgets"]["collation"] = json!("utf8mb4_general_ci");
    state["mysql_tables"]["copy"]["widgets"]["columns"][0][2]["collation"] =
        json!("utf8mb4_general_ci");
    put_state(&world, &state);
    assert_eq!(mysql_restore(&system, &order).expect("repair"), 1);
    let state = world.state();
    let table = &state["mysql_tables"]["copy"]["widgets"];
    assert_eq!(table["collation"], "utf8mb4_unicode_ci");
    assert_eq!(table["columns"][0][2]["collation"], "utf8mb4_bin");
}

#[test]
fn mysql_dump_reads_repeatable_read_when_the_server_default_is_read_committed() {
    let world = world(&json!({
        "mysql_isolation": "READ COMMITTED",
        "commit_during_dump": true,
        "mysql_tables": {
            "app": {
                "parent": {"columns": [["id", "int"]], "rows": [["1"]]},
                "child": {"columns": [["id", "int"], ["parent_id", "int"]], "rows": [["1", "1"]]}
            }
        }
    }));
    let system = system();
    let dumped = mysql_dump(&system, &dump_order(&world, "app")).expect("dump");
    let mut state = world.state();
    state["commit_during_dump"] = json!(false);
    put_state(&world, &state);
    let sql: Vec<_> = world
        .calls()
        .iter()
        .map(|call| call.stdin.clone())
        .collect();
    let set = sql
        .iter()
        .position(|item| item == "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .expect("isolation");
    let start = sql
        .iter()
        .position(|item| item == "START TRANSACTION WITH CONSISTENT SNAPSHOT")
        .expect("start");
    assert!(set < start);
    let order = restore_mysql(&world, "copy", "app", &dumped.sha256);
    assert_eq!(mysql_restore(&system, &order).expect("restore"), 1);
    let state = world.state();
    assert_eq!(
        state["mysql_tables"]["copy"]["parent"]["rows"],
        json!([["1"]])
    );
    assert_eq!(
        state["mysql_tables"]["copy"]["child"]["rows"],
        json!([["1", "1"]])
    );
    assert_eq!(
        state["mysql_tables"]["app"]["child"]["rows"],
        json!([["1", "2"]])
    );
}

#[test]
fn mysql_restore_keeps_the_destination_when_the_stage_is_not_innodb() {
    let world = world(&json!({
        "mysql_tables": {
            "src": {"widgets": {"columns": [["id", "int"]], "rows": [["1"]]}},
            "copy": {"widgets": {"columns": [["id", "int"]], "rows": [["9"]], "engine": "InnoDB"}}
        }
    }));
    let system = system();
    let dumped = mysql_dump(&system, &dump_order(&world, "src")).expect("dump");
    let mut state = world.state();
    state["mysql_stage_engine"] = json!("MyISAM");
    put_state(&world, &state);
    let before = world.calls().len();
    let order = restore_mysql(&world, "copy", "src", &dumped.sha256);
    let error = mysql_restore(&system, &order).expect_err("stage");
    assert_eq!(error.code, "mysql.not_converged");
    let state = world.state();
    assert_eq!(
        state["mysql_tables"]["copy"]["widgets"]["rows"],
        json!([["9"]])
    );
    let names: BTreeSet<_> = state["mysql_tables"]["copy"]
        .as_object()
        .expect("tables")
        .keys()
        .cloned()
        .collect();
    assert_eq!(names, BTreeSet::from(["widgets".to_owned()]));
    assert!(world.calls()[before..]
        .iter()
        .any(|call| call.stdin.contains("ENGINE=InnoDB")));
    assert!(world.calls()[before..]
        .iter()
        .all(|call| !call.stdin.starts_with("RENAME TABLE")));
    let mut state = world.state();
    state
        .as_object_mut()
        .expect("state")
        .remove("mysql_stage_engine");
    put_state(&world, &state);
    assert_eq!(mysql_restore(&system, &order).expect("retry"), 1);
    assert_eq!(
        world.state()["mysql_tables"]["copy"]["widgets"]["rows"],
        json!([["1"]])
    );
}

#[test]
fn mysql_restore_refuses_the_same_database_on_another_server() {
    let world = world(&json!({"mysql_tables": tables()}));
    let system = system();
    let mut alpha = dump_order(&world, "app");
    alpha["server"] = json!("alpha");
    alpha["connection"] = json!("alpha-app");
    let mut beta = dump_order(&world, "app");
    beta["server"] = json!("beta");
    beta["connection"] = json!("beta-app");
    beta["path"] = json!(world.dir.join("beta.snap").display().to_string());
    let dumped_alpha = mysql_dump(&system, &alpha).expect("alpha");
    let dumped_beta = mysql_dump(&system, &beta).expect("beta");
    assert_ne!(dumped_alpha.sha256, dumped_beta.sha256);
    let calls = world.calls().len();
    let mut crossed = restore_mysql(&world, "copy", "app", &dumped_beta.sha256);
    crossed["server"] = json!("alpha");
    crossed["connection"] = json!("alpha-app");
    crossed["path"] = beta["path"].clone();
    let error = mysql_restore(&system, &crossed).expect_err("server");
    assert_eq!(error.code, "mysql.source_mismatch");
    assert_eq!(world.calls().len(), calls);
    crossed["server"] = json!("beta");
    crossed["connection"] = json!("alpha-app");
    let error = mysql_restore(&system, &crossed).expect_err("connection");
    assert_eq!(error.code, "mysql.source_mismatch");
    assert_eq!(world.calls().len(), calls);
    crossed["connection"] = json!("beta-app");
    assert_eq!(mysql_restore(&system, &crossed).expect("beta"), 1);
}
