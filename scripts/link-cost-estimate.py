#!/usr/bin/env python3
"""Estimate the disk cost per row of the Phase 5 `links` table (stdlib only).

Builds a throwaway SQLite database with the real V7 schema (WITHOUT ROWID table plus the
`links_dst` index), fills it with random URLs of about 50 characters and 1 to 4 short anchor
words, and prints total bytes per link. Real URLs are usually longer, so treat the result as a
lower bound. Usage: python3 scripts/link-cost-estimate.py
"""
import os
import random
import sqlite3
import string
import tempfile

random.seed(42)
HOSTS = ["example.com", "docs.rs", "en.wikipedia.org", "github.com",
         "developer.mozilla.org", "stackoverflow.com", "blog.rust-lang.org"]
DOCS, PER_DOC = 2000, 40


def word(n):
    return "".join(random.choice(string.ascii_lowercase) for _ in range(n))


path = os.path.join(tempfile.mkdtemp(), "links.db")
conn = sqlite3.connect(path)
conn.executescript("""
CREATE TABLE documents(id INTEGER PRIMARY KEY);
CREATE TABLE links (
  src_doc_id INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
  dst_url TEXT NOT NULL, anchor TEXT NOT NULL,
  PRIMARY KEY (src_doc_id, dst_url)) WITHOUT ROWID;
CREATE INDEX links_dst ON links(dst_url);
""")
rows = 0
for doc in range(1, DOCS + 1):
    conn.execute("INSERT INTO documents VALUES (?)", (doc,))
    for _ in range(PER_DOC):
        url = "https://%s/%s/%s/%s" % (random.choice(HOSTS), word(6), word(8), word(10))
        anchor = " ".join(word(random.randint(3, 9)) for _ in range(random.randint(1, 4)))
        conn.execute("INSERT OR IGNORE INTO links VALUES (?, ?, ?)", (doc, url, anchor))
        rows += 1
conn.commit()
conn.execute("VACUUM")
conn.close()
size = os.path.getsize(path)
print("links %d, database bytes %d, bytes per link %.1f" % (rows, size, size / rows))
os.remove(path)
