# Security policy

## Reporting a vulnerability

Please report a suspected vulnerability privately, not in a public issue.

Use GitHub's private vulnerability reporting for this repository: open the repository's **Security** tab and choose **Report a vulnerability**.

<!-- TODO(project owner): confirm this channel before release. Check that private vulnerability reporting is switched on in the repository settings (Settings, Code security), and add a contact address or key here only if you want one. Do not publish a placeholder address. -->

Please include what you found, the version (`furrowly --version`) and operating system, and steps to reproduce it. Do not include real API keys or your own index. We aim to acknowledge a report and keep you informed. This is a small project, so we cannot promise a response time, and we cannot offer a bounty.

Please give us a reasonable time to fix a problem before you publish it.

## Supported versions

Furrowly has not had a stable release yet. Until it does, only the latest release (or, before the first release, the `main` branch) receives security fixes. Once there are numbered releases, this section will say which ones are supported.

## What is in scope

These are the things Furrowly is built to protect, and a failure of any of them is a vulnerability:

- **Fetching untrusted content.** A web page, feed, PDF or Office file must not be able to run code, read local files, make Furrowly reach private or loopback addresses (server-side request forgery), or exhaust memory or time without limit. Parsing happens in a separate worker process with size and time limits. See [docs/how-it-works.md](docs/how-it-works.md).
- **Instructions hidden in content.** Page text and LLM output are data. Text on a page that tries to steer an agent or the cited-answer feature must not gain tools, files or secrets.
- **Local access control.** The local socket is readable by your user only, and the HTTP API listens on `127.0.0.1` and needs a token. Another user or a web page in your browser must not be able to use them.
- **Secrets.** API keys and tokens must not appear in logs, errors, the index, command lines or results. See [docs/privacy.md](docs/privacy.md).
- **Team mode.** Key checks, scopes, rate limits, TLS settings and the audit log. Its design and its stated limits are in [docs/team-mode.md](docs/team-mode.md); the limits listed there (for example that the index is shared by every key holder) are known and are not vulnerabilities.
- **Downloads.** Model files are fetched only on request and checked against a stored checksum.
- **Release files.** The release pipeline and the checksums that ship with each download.

## What is out of scope

- Problems that need an attacker who already controls your computer or your user account, including reading `furrowly.toml` (it holds provider keys in plain text, readable only by you; see [docs/privacy.md](docs/privacy.md)).
- Weaknesses in a search provider, an LLM endpoint or a website you chose to contact.
- The macOS build being unsigned and not notarized. This is a known, documented choice (see [docs/install.md](docs/install.md)).
- A search provider seeing your queries, or a site seeing your IP address when Furrowly fetches a page. These are described in [docs/privacy.md](docs/privacy.md).
- Denial of service by someone who is allowed to use a team-mode key within its rate limits, or by running the tool on very large inputs you chose.
- Findings in dependencies that Furrowly does not use in a reachable way. Please still report a dependency with a known, reachable issue.

## Threat model in short

Furrowly assumes the pages it reads, the search results it gets and the text from your LLM are hostile, and that other programs and users on the same computer, and anyone on the same network as a team-mode listener, are untrusted. It assumes the computer, your account and the software you chose to install are not compromised. It makes no promise about the privacy of what you send to third parties you configure.
