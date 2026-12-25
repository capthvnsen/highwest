# probe-seed.py KIND MB FILE
import glob, os, shutil, sqlite3, sys
kind, mb, path = sys.argv[1], int(sys.argv[2]), sys.argv[3]
shutil.copy("tests/fixtures/h10-highwest.db", path)
c = sqlite3.connect(path, isolation_level=None)
c.execute("pragma synchronous=off")
if kind == "photos":
    for i, f in enumerate(sorted(glob.glob("migrations/*.sql")), 1):
        if i <= 12: continue
        if f >= "migrations/0071": break
        s = open(f).read()
        c.execute("pragma foreign_keys=off")
        c.executescript("begin;" + s + ";pragma user_version=%d;commit" % i)
c.execute("begin")
if kind == "activity":
    row = ("x" * 1000,)
    for _ in range(mb * 900):
        c.execute("INSERT INTO activity (at, actor, action, object, detail) VALUES (1, 'system', 'release-check', 'settings', ?)", row)
elif kind == "messages":
    n = mb * 900
    c.executemany("INSERT INTO contacts (id, first_name, last_name, email, source, text_consent, created_at, updated_at) VALUES (?, 'A', 'B', ?, 'manual', 'none', 1, 1)", ((10 + i, "a%d@example.com" % i) for i in range(n // 5)))
    c.executemany("INSERT INTO messages (contact_id, channel, direction, our_id, from_addr, to_addr, body, state, author, created_at) VALUES (?, 'email', ?, ?, 'a@example.com', 'b@example.com', ?, ?, 'person:x', ?)",
        ((10 + i % (n // 5), "in" if i % 2 else "out", "p%d" % i, "x" * 850, "received" if i % 2 else ("failed" if i % 10 == 0 else "sent"), i) for i in range(n)))
else:
    for i in range(mb):
        c.execute("INSERT INTO photos (message_id, state, created_at, kind, size, bytes) VALUES (1, 'kept', 1, 'image/jpeg', 1000000, ?)", (os.urandom(1000000),))
c.execute("commit")
print(kind, mb, "size", os.path.getsize(path), "version", c.execute("pragma user_version").fetchone()[0])
