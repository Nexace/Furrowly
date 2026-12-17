#!/usr/bin/env python3
"""Deterministic fixture for the SDK matrix: a tiny site plus a SearXNG-compatible /search stub.
Usage: fixture_server.py PORT   (binds 127.0.0.1 only; stdlib only)."""
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse

PAGES = {
    "/": ("Fixture Home", "Welcome to the fixture site.", ["/alpha", "/beta", "/gamma"]),
    "/alpha": ("Alpha Ownership Guide", "Alpha explains rust ownership and borrowing rules in depth.", ["/beta"]),
    "/beta": ("Beta Lifetimes Guide", "Beta covers rust lifetimes and the borrow checker.", ["/gamma"]),
    "/gamma": ("Gamma Async Guide", "Gamma describes rust async runtimes such as tokio.", ["/"]),
}


def html(path):
    title, body, links = PAGES[path]
    ld = ""
    if path == "/alpha":  # structured data for the extract routes
        ld = ('<script type="application/ld+json">{"@context":"https://schema.org","@type":"Product",'
              '"name":"Acme Widget","offers":{"@type":"Offer","price":"19.99","priceCurrency":"USD"}}</script>')
    anchors = "".join(f'<li><a href="{l}">{PAGES[l][0]}</a></li>' for l in links)
    return (f"<!doctype html><html lang=\"en\"><head><title>{title}</title>"
            f"<meta name=\"description\" content=\"{body}\">{ld}</head><body><main><h1>{title}</h1>"
            f"<p>{body} " + "This sentence pads the page so extraction has real prose to work with. " * 8 +
            f"</p><ul>{anchors}</ul></main></body></html>").encode()


class Handler(BaseHTTPRequestHandler):
    base = ""

    def log_message(self, *args):
        pass

    def send(self, code, body, ctype):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path = urlparse(self.path).path
        if path == "/search":  # SearXNG JSON API stand-in
            results = [{"url": self.base + p, "title": PAGES[p][0], "content": PAGES[p][1]}
                       for p in ("/alpha", "/beta", "/gamma")]
            return self.send(200, json.dumps({"results": results}).encode(), "application/json")
        if path == "/robots.txt":
            return self.send(200, b"User-agent: *\nAllow: /\n", "text/plain")
        if path == "/sitemap.xml":
            urls = "".join(f"<url><loc>{self.base}{p}</loc></url>" for p in PAGES)
            return self.send(200, ('<?xml version="1.0"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">'
                                   + urls + "</urlset>").encode(), "application/xml")
        if path in PAGES:
            return self.send(200, html(path), "text/html; charset=utf-8")
        self.send(404, b"not found", "text/plain")


if __name__ == "__main__":
    port = int(sys.argv[1])
    Handler.base = f"http://127.0.0.1:{port}"
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
