"""Allows only the page's own inline script, by its hash.

Trunk puts a small loader script inline in index.html, whose text changes
with every build (it names the build's hashed files), so the page's Content
Security Policy can't list its hash in advance. Run after each build (Trunk.toml
does, as a post_build hook), this replaces 'unsafe-inline' in the policy's
script-src with the SHA-256 of each inline script: no other inline script
could run, should one ever end up in the page.

Usage: python3 csp_hash.py [folder with index.html]
(default: $TRUNK_STAGING_DIR, which trunk sets for hooks)
"""

import base64
import hashlib
import os
import re
import sys


def main():
    folder = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("TRUNK_STAGING_DIR")
    if not folder:
        sys.exit("csp_hash.py: no folder given and TRUNK_STAGING_DIR isn't set")
    path = os.path.join(folder, "index.html")
    with open(path, encoding="utf-8", newline="") as f:
        html = f.read()

    # The text of each inline script, exactly as the browser hashes it.
    scripts = re.findall(r"<script\b[^>]*>(.*?)</script>", html, re.S | re.I)
    hashes = [
        "'sha256-%s'" % base64.b64encode(hashlib.sha256(text.encode("utf-8")).digest()).decode()
        for text in scripts
        if text.strip()
    ]

    policy = re.search(r"script-src[^;\"]*", html)
    if not policy:
        sys.exit("csp_hash.py: no script-src in %s's Content-Security-Policy" % path)
    directive = policy.group(0)
    if "'unsafe-inline'" not in directive:
        return  # Done already (run twice).
    allowed = directive.replace("'unsafe-inline'", " ".join(hashes)).replace("  ", " ").rstrip()
    html = html[: policy.start()] + allowed + html[policy.end():]
    with open(path, "w", encoding="utf-8", newline="") as f:
        f.write(html)


if __name__ == "__main__":
    main()
