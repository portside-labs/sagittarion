# -*- coding: utf-8 -*-
"""
Sagittarion remote SQLite helper.

Sent to the remote host over SSH (one base64 line on stdin, read by a short bootstrap passed to
`python3 -c`) and run with the host's Python. It opens the SQLite file in place and answers
newline-delimited JSON requests on stdin with newline-delimited JSON messages on stdout.

Constraints:
  * Standard library only.
  * Python 3.5+ (no f-strings, no walrus, no ordered-dict assumptions).
  * Everything on stdout is a protocol line; diagnostics go to stderr.

Protocol
--------
Startup: prints "__SAGITTARION_READY__ <token>". Output before that line (shell noise) is ignored.

Every message starts with '{"id":<id>,' so the client can route it without parsing the rest.
Request:  {"id": 1, "op": "exec", ...}
Streamed: {"id": 1, "columns": [...]} / {"id": 1, "rows": [[...], ...]} / {"id": 1, "end": {...}} /
          {"id": 1, "done": {...}}
Final:    {"id": 1, "ok": true, "tx": false, ...} or {"id": 1, "ok": false, "error": "...", "tx": false}

Two lanes: "main" (the user's statements, edits; its connection owns transactions) and "meta" (sidebar
and structure queries on a second, read-only connection, so they are not stuck behind a long query).
Meta requests run on the main lane when it is idle or inside a transaction, so they see what it sees;
otherwise on the meta connection, which mirrors the main connection's ATTACHed files (not its temp schema).
Only the main lane touches the main connection (besides interrupting it): with some SQLite builds even
reading its transaction state from another thread waits until the statement it runs ends.

"cancel" is handled by the stdin reader thread: it interrupts the statement the main lane is running.

Values: integers, finite floats, text and null are plain JSON. Blobs are {"$b": base64, "n": size}
(with "t": true and only the first BLOB_PREVIEW bytes when larger than BLOB_INLINE). Infinite floats are
{"$f": "inf"} / {"$f": "-inf"}.
"""
import sys
import os
import re
import json
import time
import base64
import socket
import sqlite3
import platform
import threading
import traceback

try:
    import queue
except ImportError:  # pragma: no cover
    import Queue as queue  # type: ignore

try:
    from urllib.parse import quote as url_quote
except ImportError:  # pragma: no cover
    from urllib import quote as url_quote  # type: ignore

READY_PREFIX = '__SAGITTARION_READY__'
BLOB_INLINE = 1024 * 1024
BLOB_PREVIEW = 64 * 1024
FIRST_CHUNK = 100
MAX_CHUNK = 10000
CHUNK_BYTES = 512 * 1024
META_OPS = ('meta',)

out_lock = threading.Lock()
pending_lock = threading.Lock()
state = {
    'main': None,         # main connection
    'meta': None,         # read-only connection for the meta lane (lazily opened)
    'meta_failed': False, # opening it failed: meta requests use the main lane
    'path': None,
    'readonly': False,
    'pending': 0,         # requests queued for or running on the main lane
    'attached': (),       # (name, file) of databases ATTACHed on the main connection
    'meta_attached': {},  # name -> file, as mirrored on the meta connection
    'job': (None, threading.Event()),  # (id, cancel event) of that request; replaced as a whole
    'cancelled': set(),   # ids cancelled before the main lane got to them
    'tx': False,          # the main connection was in a transaction when its lane last finished a request
}


class AgentError(Exception):
    """An error reported to the client as a plain message."""


# ---------------------------------------------------------------------------------------------------------
# Output
# ---------------------------------------------------------------------------------------------------------

def write_line(data):
    payload = data.encode('utf-8', 'replace') + b'\n'
    with out_lock:
        try:
            sys.stdout.buffer.write(payload)
            sys.stdout.buffer.flush()
        except (IOError, OSError, ValueError):
            # The client went away.
            os._exit(0)


def dumps(obj):
    return json.dumps(obj, ensure_ascii=False, separators=(',', ':'), default=json_default, allow_nan=False)


def send(rid, obj):
    """Writes one message; the id always comes first."""
    try:
        body = dumps(obj)
    except ValueError:
        body = dumps(sanitize(obj))
    head = '{"id":' + json.dumps(rid)
    write_line(head + ('}' if body == '{}' else ',' + body[1:]))


def log(msg):
    try:
        sys.stderr.write(msg + '\n')
        sys.stderr.flush()
    except Exception:
        pass


# ---------------------------------------------------------------------------------------------------------
# Values
# ---------------------------------------------------------------------------------------------------------

def json_default(v):
    if isinstance(v, (bytes, bytearray, memoryview)):
        b = bytes(v)
        n = len(b)
        if n > BLOB_INLINE:
            return {'$b': base64.b64encode(b[:BLOB_PREVIEW]).decode('ascii'), 'n': n, 't': True}
        return {'$b': base64.b64encode(b).decode('ascii'), 'n': n}
    return str(v)


def sanitize(v):
    """Replaces infinite floats (not valid JSON) with tagged values; NaN cannot be stored in SQLite."""
    t = type(v)
    if t is float:
        if v != v:
            return None
        if v == float('inf'):
            return {'$f': 'inf'}
        if v == float('-inf'):
            return {'$f': '-inf'}
        return v
    if t is list or t is tuple:
        return [sanitize(x) for x in v]
    if t is dict:
        return dict((k, sanitize(x)) for k, x in v.items())
    return v


def value_type(v):
    if v is None:
        return None
    t = type(v)
    if t is int:
        return 'int'
    if t is float:
        return 'real'
    if t is str:
        return 'text'
    return 'blob'


def qi(name):
    return '"' + str(name).replace('"', '""') + '"'


def lossy_text(b):
    return b.decode('utf-8', 'replace')


# ---------------------------------------------------------------------------------------------------------
# Statements
# ---------------------------------------------------------------------------------------------------------

_COMMENT_RE = re.compile(r'--[^\n]*|/\*.*?\*/', re.S)


def is_blank_sql(sql):
    return not _COMMENT_RE.sub('', sql).strip()


def split_statements(sql):
    """Splits a script with sqlite3.complete_statement (knows literals, comments and trigger bodies)."""
    statements = []
    buf = ''
    parts = sql.split(';')
    last = len(parts) - 1
    for i, part in enumerate(parts):
        buf += part
        if i < last:
            buf += ';'
        if sqlite3.complete_statement(buf):
            if not is_blank_sql(buf):
                statements.append(buf.strip())
            buf = ''
    if not is_blank_sql(buf):
        statements.append(buf.strip())
    return statements


def first_word(sql):
    s = _COMMENT_RE.sub(' ', sql).strip()
    m = re.match(r'[A-Za-z]+', s)
    return m.group(0).upper() if m else ''


def connect(path, readonly):
    if readonly:
        c = sqlite3.connect('file:%s?mode=ro' % url_quote(path), uri=True, isolation_level=None,
                            timeout=5.0, check_same_thread=False)
    else:
        c = sqlite3.connect(path, isolation_level=None, timeout=5.0, check_same_thread=False)
    c.text_factory = lossy_text
    return c


# ---------------------------------------------------------------------------------------------------------
# Operations
# ---------------------------------------------------------------------------------------------------------

def op_open(rid, req):
    raw = req.get('path') or ''
    if not raw:
        raise AgentError('Choose a database file')
    path = os.path.expanduser(raw)
    if not os.path.isabs(path):
        path = os.path.abspath(path)
    readonly = bool(req.get('readonly'))
    exists = os.path.exists(path)
    if exists and os.path.isdir(path):
        raise AgentError('%s is a folder, not a database file' % path)
    if not exists and (readonly or not req.get('create')):
        raise AgentError('No such file on the remote host: %s' % path)
    try:
        c = connect(path, readonly)
    except sqlite3.Error as e:
        raise AgentError('Could not open %s: %s' % (path, e))
    try:
        journal = c.execute('PRAGMA journal_mode').fetchone()[0]
        page_size = c.execute('PRAGMA page_size').fetchone()[0]
        page_count = c.execute('PRAGMA page_count').fetchone()[0]
        encoding = c.execute('PRAGMA encoding').fetchone()[0]
    except sqlite3.DatabaseError as e:
        c.close()
        raise AgentError('%s is not a valid SQLite database: %s' % (path, e))
    if req.get('foreign_keys'):
        try:
            c.execute('PRAGMA foreign_keys = ON')
        except sqlite3.Error:
            pass
    if readonly:
        try:
            c.execute('PRAGMA query_only = ON')
        except sqlite3.Error:
            pass
    for k in ('main', 'meta'):
        if state[k] is not None:
            try:
                state[k].close()
            except Exception:
                pass
            state[k] = None
    state['main'] = c
    state['path'] = path
    state['readonly'] = readonly
    state['meta_failed'] = False
    state['attached'] = ()
    state['meta_attached'] = {}
    try:
        size = os.path.getsize(path)
    except OSError:
        size = None
    return {
        'path': path,
        # The host's own path rules: a Windows host separates folders with backslashes.
        'name': os.path.basename(path) or path,
        'readonly': readonly,
        'sqlite': sqlite3.sqlite_version,
        'python': platform.python_version(),
        'size': size,
        'page_size': page_size,
        'page_count': page_count,
        'journal': journal,
        'encoding': encoding,
        'host': socket.gethostname(),
        'writable': (not readonly) and os.access(path, os.W_OK),
    }


def meta_conn():
    """The connection for a meta request on the meta lane, with the main connection's attachments."""
    if state['meta'] is None:
        c = connect(state['path'], True)
        try:
            c.execute('PRAGMA query_only = ON')
        except sqlite3.Error:
            pass
        state['meta'] = c
        state['meta_attached'] = {}
    c = state['meta']
    want = dict(state['attached'])
    have = state['meta_attached']
    for name in list(have):
        if want.get(name) != have[name]:
            try:
                c.execute('DETACH DATABASE %s' % qi(name))
            except sqlite3.Error as e:
                log('detach %s: %s' % (name, e))
            del have[name]
    for name, path in want.items():
        if name not in have:
            try:
                c.execute('ATTACH DATABASE ? AS %s' % qi(name), ('file:%s?mode=ro' % url_quote(path),))
                have[name] = path
            except sqlite3.Error as e:
                log('attach %s: %s' % (name, e))
    return c


def note_attachments(sql):
    """After ATTACH/DETACH on the main connection, remembers its file databases for the meta lane."""
    if 'ATTACH' not in sql.upper():
        return
    try:
        rows = state['main'].execute('PRAGMA database_list').fetchall()
    except sqlite3.Error:
        return
    state['attached'] = tuple((r[1], r[2]) for r in rows if r[1] not in ('main', 'temp') and r[2])


def op_meta(rid, req, conn):
    """Runs small queries and returns every row of each: {"results": [{"rows": [...]} | {"error": ...}]}."""
    out = []
    # On the main connection (the lane was idle), make sure a filter cannot write.
    guard = conn is state['main'] and not state['readonly']
    if guard:
        conn.execute('PRAGMA query_only = ON')
    try:
        for q in req.get('queries') or []:
            try:
                cur = conn.execute(q.get('sql') or '', q.get('params') or [])
                try:
                    rows = cur.fetchall() if cur.description is not None else []
                finally:
                    cur.close()
                out.append({'rows': rows})
            except sqlite3.Error as e:
                out.append({'error': str(e)})
    finally:
        if guard:
            try:
                conn.execute('PRAGMA query_only = OFF')
            except sqlite3.Error:
                pass
    return {'results': out}


def table_decls(conn, table):
    """Declared types of a table's columns, for result headers of browse queries."""
    if not isinstance(table, dict) or not table.get('name'):
        return {}
    schema = table.get('schema') or 'main'
    rows = []
    for pragma in ('table_xinfo', 'table_info'):
        try:
            rows = conn.execute('PRAGMA %s.%s(%s)' % (qi(schema), pragma, qi(table['name']))).fetchall()
        except sqlite3.Error:
            rows = []
        if rows:
            break
    return dict((r[1], r[2] or '') for r in rows)


def stream_cursor(rid, cur, max_rows, decls):
    """Writes a result's columns, rows and end marker."""
    names = [d[0] for d in cur.description]
    cancel = state['job'][1]
    chunk = FIRST_CHUNK
    sent = 0
    more = False
    header_sent = False
    while True:
        want = chunk
        if max_rows is not None:
            want = min(want, max_rows - sent)
        rows = cur.fetchmany(want) if want > 0 else []
        if not header_sent:
            first = rows[0] if rows else None
            cols = []
            for i, n in enumerate(names):
                col = {'name': n, 'type': value_type(first[i]) if first is not None else None}
                if n in decls:
                    col['decl'] = decls[n]
                    col['src'] = True
                cols.append(col)
            send(rid, {'columns': cols})
            header_sent = True
        if rows:
            try:
                body = dumps(rows)
            except ValueError:
                body = dumps(sanitize(rows))
            write_line('{"id":' + json.dumps(rid) + ',"rows":' + body + '}')
            sent += len(rows)
            if len(body) < CHUNK_BYTES // 2 and chunk < MAX_CHUNK:
                chunk = min(chunk * 2, MAX_CHUNK)
            elif len(body) > CHUNK_BYTES * 2 and chunk > 10:
                chunk = max(chunk // 2, 10)
        if cancel.is_set():
            break
        if max_rows is not None and sent >= max_rows:
            more = cur.fetchone() is not None
            break
        if len(rows) < want or not rows:
            break
    send(rid, {'end': {'more': more, 'rows': sent}})


def run_one(rid, conn, sql, max_rows, decls):
    before = conn.total_changes
    t0 = time.time()
    cur = conn.cursor()
    try:
        cur.execute(sql)
        if cur.description is not None:
            stream_cursor(rid, cur, max_rows, decls)
        else:
            n = cur.rowcount
            if n is None or n < 0:
                n = conn.total_changes - before
            send(rid, {'done': {'changes': n, 'verb': first_word(sql), 'ms': round((time.time() - t0) * 1000, 1)}})
    finally:
        try:
            cur.close()
        except Exception:
            pass


def op_exec(rid, req, conn):
    sql = req.get('sql') or ''
    max_rows = req.get('max_rows')
    if max_rows is not None:
        max_rows = max(0, int(max_rows))
    ro = bool(req.get('read_only')) and not state['readonly']
    decls = table_decls(conn, req.get('table')) if req.get('table') else {}
    if ro:
        conn.execute('PRAGMA query_only = ON')
    try:
        try:
            run_one(rid, conn, sql, max_rows, decls)
        except (sqlite3.Warning, sqlite3.ProgrammingError) as e:
            # "You can only execute one statement at a time": run the script statement by statement.
            if 'one statement' not in str(e):
                raise
            for st in split_statements(sql):
                if state['job'][1].is_set():
                    raise sqlite3.OperationalError('interrupted')
                run_one(rid, conn, st, max_rows, decls)
    finally:
        if ro:
            try:
                conn.execute('PRAGMA query_only = OFF')
            except sqlite3.Error:
                pass
    note_attachments(sql)
    if state['job'][1].is_set():
        raise sqlite3.OperationalError('interrupted')
    return {}


def op_apply(rid, req, conn):
    """Runs edit statements in one transaction; each one marked "one" must change exactly one row."""
    if state['readonly']:
        raise AgentError('This connection is read only')
    statements = req.get('statements') or []
    if not statements:
        return {'applied': 0}
    nested = conn.in_transaction
    conn.execute('SAVEPOINT sag_apply' if nested else 'BEGIN IMMEDIATE')
    failure = None
    for i, st in enumerate(statements):
        sql = st.get('sql') or ''
        try:
            cur = conn.execute(sql)
            n = cur.rowcount
            cur.close()
        except sqlite3.Error as e:
            failure = {'error': str(e), 'change': i, 'sqlite': True, 'code': error_name(e)}
            break
        if st.get('one') and n != 1:
            failure = {'error': 'Change %d of %d would affect %d rows instead of one; nothing was applied.\n%s'
                       % (i + 1, len(statements), n, sql), 'change': i}
            break
    if failure is None:
        conn.execute('RELEASE sag_apply' if nested else 'COMMIT')
        return {'applied': len(statements)}
    try:
        if nested:
            conn.execute('ROLLBACK TO sag_apply')
            conn.execute('RELEASE sag_apply')
        else:
            conn.execute('ROLLBACK')
    except sqlite3.Error:
        pass
    failure['ok'] = False
    return failure


def op_ping(rid, req, conn):
    return {'time': time.time()}


def op_close(rid, req, conn):
    return {}


OPS = {
    'exec': op_exec,
    'meta': op_meta,
    'apply': op_apply,
    'ping': op_ping,
    'close': op_close,
}


def error_name(e):
    name = getattr(e, 'sqlite_errorname', None)
    return name if isinstance(name, str) else None


def in_tx(lane):
    """Whether the main connection is in a transaction. Only the main lane asks the connection; other
    threads get what it saw after its last request (SQLite 3.54 makes the question wait for a running
    statement to end)."""
    if lane == 'main':
        c = state['main']
        try:
            state['tx'] = bool(c is not None and c.in_transaction)
        except Exception:
            state['tx'] = False
    return state['tx']


def handle(req, lane):
    """Runs a request; returns its final message (streamed messages are sent on the way)."""
    rid = req.get('id')
    op = req.get('op')
    try:
        if op == 'open':
            result = op_open(rid, req)
        else:
            handler = OPS.get(op)
            if handler is None:
                raise AgentError('Unknown operation: %r' % (op,))
            if state['main'] is None:
                raise AgentError('No database is open')
            conn = state['main']
            if lane == 'meta':
                conn = meta_conn()
            result = handler(rid, req, conn) or {}
        if 'ok' not in result:
            result['ok'] = True
        result['tx'] = in_tx(lane)
        return result
    except AgentError as e:
        return {'ok': False, 'error': str(e), 'tx': in_tx(lane)}
    except sqlite3.Error as e:
        return {'ok': False, 'error': str(e), 'sqlite': True, 'code': error_name(e), 'tx': in_tx(lane)}
    except Exception as e:
        return {'ok': False, 'error': 'Helper failure: %s' % e, 'trace': traceback.format_exc(), 'tx': in_tx(lane)}


def to_main(main_q, req):
    with pending_lock:
        state['pending'] += 1
    main_q.put(req)


def main_done():
    with pending_lock:
        state['pending'] -= 1


def main_busy():
    with pending_lock:
        return state['pending'] > 0


# ---------------------------------------------------------------------------------------------------------
# Lanes
# ---------------------------------------------------------------------------------------------------------

def main_lane(q):
    while True:
        req = q.get()
        if req is None:
            return
        rid = req.get('id')
        # Publish the job before looking for an early cancel; the reader does the opposite, so a cancel
        # racing with the start is seen by at least one of them.
        state['job'] = (rid, threading.Event())
        cancelled = state['cancelled']
        if isinstance(rid, int):
            # Requests reach this lane in id order: older cancellations can be forgotten.
            for old in [i for i in list(cancelled) if i < rid]:
                cancelled.discard(old)
            if rid in cancelled:
                cancelled.discard(rid)
                state['job'] = (None, threading.Event())
                main_done()
                send(rid, {'ok': False, 'error': 'interrupted', 'sqlite': True, 'tx': in_tx('main')})
                continue
        try:
            final = handle(req, 'main')
        finally:
            state['job'] = (None, threading.Event())
            # Idle before the reply goes out: the client's next metadata request may use this lane.
            main_done()
        send(rid, final)
        if req.get('op') == 'close':
            return


def meta_lane(q, main_q):
    while True:
        req = q.get()
        if req is None:
            return
        if state['meta'] is None and not state['meta_failed'] and state['main'] is not None:
            try:
                meta_conn()
            except Exception as e:
                log('meta connection failed, using the main lane: %s' % e)
                state['meta_failed'] = True
        if state['meta_failed']:
            to_main(main_q, req)
        else:
            send(req.get('id'), handle(req, 'meta'))


def interrupt_all():
    for k in ('main', 'meta'):
        c = state[k]
        if c is not None:
            try:
                c.interrupt()
            except Exception:
                pass


def reader(main_q, meta_q):
    stdin = sys.stdin.buffer
    try:
        while True:
            line = stdin.readline()
            if not line:
                break
            line = line.strip()
            if not line:
                continue
            try:
                req = json.loads(line.decode('utf-8'))
            except Exception as e:
                send(None, {'ok': False, 'error': 'Malformed request: %s' % e})
                continue
            if not isinstance(req, dict):
                send(None, {'ok': False, 'error': 'Malformed request'})
                continue
            op = req.get('op')
            if op == 'cancel':
                target = req.get('target')
                if target is not None:
                    # Possibly not running yet: refuse it when its turn comes.
                    state['cancelled'].add(target)
                job = state['job']
                if target is None or target == job[0]:
                    job[1].set()
                    c = state['main']
                    if c is not None:
                        try:
                            c.interrupt()
                        except Exception:
                            pass
                if req.get('id') is not None:
                    send(req.get('id'), {'ok': True})
                continue
            if op in META_OPS and main_busy() and not in_tx('reader') and not state['meta_failed']:
                meta_q.put(req)
            else:
                to_main(main_q, req)
    except Exception as e:
        log('reader failed: %s' % e)
    # The client is gone (or closed stdin): stop whatever runs and leave. SQLite rolls back an open
    # transaction from its journal the next time the file is opened.
    interrupt_all()
    os._exit(0)


def main():
    token = sys.argv[-1] if len(sys.argv) > 1 else ''
    main_q = queue.Queue()
    meta_q = queue.Queue()
    t = threading.Thread(target=reader, args=(main_q, meta_q))
    t.daemon = True
    t.start()
    m = threading.Thread(target=meta_lane, args=(meta_q, main_q))
    m.daemon = True
    m.start()
    write_line(READY_PREFIX + ' ' + token)
    main_lane(main_q)
    interrupt_all()
    for k in ('meta', 'main'):
        c = state[k]
        if c is not None:
            try:
                c.close()
            except Exception:
                pass
    try:
        sys.stdout.buffer.flush()
    except Exception:
        pass
    os._exit(0)


main()
