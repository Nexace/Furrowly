// Client-side gate for every URL sent to the core. URL only, never page content.

export const CORE_PORT = "47615";

const SECRET_PARAM =
  /^(token|access_token|id_token|refresh_token|auth|auth_token|code|key|api_key|apikey|secret|sig|signature|otp|nonce|session|sessionid|password|passwd|pwd|magic|ticket|x-amz-signature|x-amz-security-token|x-goog-signature)$/i;
// One-time-link and auth path words, matched as whole path segments (split on - _ . too).
const SENSITIVE_WORDS = new Set([
  "login", "logout", "signin", "signout", "signup", "oauth", "oauth2", "sso", "saml", "callback",
  "magic", "magiclink", "reset", "invite", "invitation", "verify", "verification", "confirm",
  "activate", "activation", "unsubscribe", "authorize", "auth", "2fa", "mfa", "otp",
]);
const SENSITIVE_PAIRS = ["magic link", "password reset", "reset password", "auth callback", "sign in", "log in", "sign up"];

function sensitiveParams(search) {
  for (const k of new URLSearchParams(search).keys()) if (SECRET_PARAM.test(k)) return true;
  return false;
}

function sensitivePath(pathname) {
  let decoded = pathname;
  try {
    decoded = decodeURIComponent(pathname.replace(/%(?![0-9a-f]{2})/gi, "%25"));
  } catch {
    // Invalid UTF-8 percent sequences (for example %ff) keep the raw pathname.
  }
  const words = decoded
    .toLowerCase()
    .split(/[/\-_.\s]+/)
    .filter(Boolean);
  if (words.some((w) => SENSITIVE_WORDS.has(w))) return true;
  const joined = ` ${words.join(" ")} `;
  return SENSITIVE_PAIRS.some((p) => joined.includes(` ${p} `));
}

function privateHost(host) {
  host = host.replace(/\.+$/, "");
  if (!host.includes(".") && !host.includes(":")) return true; // intranet single label, localhost
  if (/\.(local|localhost|internal|lan|home|corp|intranet)$/.test(host)) return true;
  if (host.startsWith("[")) return /^\[(::1?|f[cd]|fe[89ab])/i.test(host);
  const m = host.match(/^(\d+)\.(\d+)\.\d+\.\d+$/);
  if (!m) return false;
  const [a, b] = [Number(m[1]), Number(m[2])];
  return a === 0 || a === 10 || a === 127 || (a === 169 && b === 254) || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 100 && b >= 64 && b <= 127);
}

/** Why a URL must not be sent, or null if it may. */
export function blockReason(url, incognito = false, corePort = CORE_PORT) {
  if (incognito) return "private window";
  let u;
  try { u = new URL(url); } catch { return "not a URL"; }
  if (u.protocol !== "http:" && u.protocol !== "https:") return "only http and https pages are indexed";
  if (u.username || u.password) return "URL carries credentials";
  if (u.port === String(corePort) && /^(127\.|localhost|\[::1\])/.test(u.hostname.replace(/\.+$/, ""))) return "Furrowly's own page";
  if (privateHost(u.hostname)) return "private or local address";
  if (sensitiveParams(u.search) || sensitivePath(u.pathname)) return "one-time or sign-in link";
  const frag = u.hash.slice(1);
  if (frag && (sensitiveParams(frag.includes("?") ? frag.slice(frag.indexOf("?")) : frag) || sensitivePath(frag.split("?")[0]))) {
    return "one-time or sign-in link";
  }
  return null;
}

export const shouldReport = (url, incognito, corePort = CORE_PORT) =>
  typeof url === "string" && blockReason(url, incognito, corePort) === null;
