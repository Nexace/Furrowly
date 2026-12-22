//! API tokens (Raindrop, GitHub, the local API, the LLM provider, OpenAlex) kept in
//! `<config_dir>/credentials.toml`.
//!
//! Tokens never reach logs, error messages, `Debug` output, the database or
//! argv. On Unix the file is created owner-only (0600) and loading refuses a
//! file that group or others can read. On Windows the file is given a protected
//! owner-only DACL (current user and SYSTEM, inherited ACEs removed) and loading
//! refuses a file whose DACL grants read access to any principal other than
//! the current user, SYSTEM or `BUILTIN\Administrators`.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "credentials.toml";

/// Serialises the tests that change process environment variables.
#[cfg(test)]
pub(crate) static TEST_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Which token a call refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKey {
    Raindrop,
    Github,
    ApiToken,
    LlmApiKey,
    OpenalexApiKey,
    Brave,
    Tavily,
    Marginalia,
    StackExchange,
}

impl SecretKey {
    fn env_name(self) -> &'static str {
        match self {
            SecretKey::Raindrop => "FURROWLY_RAINDROP_TOKEN",
            SecretKey::Github => "FURROWLY_GITHUB_TOKEN",
            SecretKey::ApiToken => "FURROWLY_API_TOKEN",
            SecretKey::LlmApiKey => "FURROWLY_LLM_API_KEY",
            SecretKey::OpenalexApiKey => "FURROWLY_OPENALEX_API_KEY",
            SecretKey::Brave => "FURROWLY_BRAVE_API_KEY",
            SecretKey::Tavily => "FURROWLY_TAVILY_API_KEY",
            SecretKey::Marginalia => "FURROWLY_MARGINALIA_API_KEY",
            SecretKey::StackExchange => "FURROWLY_STACKEXCHANGE_KEY",
        }
    }
}

/// Loaded tokens. Unknown file keys are ignored.
///
/// Deliberately NOT `Serialize`: a plaintext token must not be able to reach
/// JSON, tracing or any other serializer by accident. `save_secret` writes the
/// file through a private repr type instead. Do not add the derive.
#[derive(Clone, Default, PartialEq, Deserialize)]
pub struct Secrets {
    #[serde(default)]
    pub raindrop_token: Option<String>,
    #[serde(default)]
    pub github_token: Option<String>,
    #[serde(default)]
    pub api_token: Option<String>,
    #[serde(default)]
    pub llm_api_key: Option<String>,
    #[serde(default)]
    pub openalex_api_key: Option<String>,
    #[serde(default)]
    pub brave_api_key: Option<String>,
    #[serde(default)]
    pub tavily_api_key: Option<String>,
    #[serde(default)]
    pub marginalia_api_key: Option<String>,
    #[serde(default)]
    pub stackexchange_key: Option<String>,
}

/// On-disk form, used only by `save_secret`.
#[derive(Serialize)]
struct FileRepr<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    raindrop_token: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    github_token: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_token: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    llm_api_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    openalex_api_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    brave_api_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tavily_api_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    marginalia_api_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stackexchange_key: Option<&'a str>,
}

/// Trims; blank means unset; control characters (newline, NUL, ...) are an error.
/// The error names the key, never the value.
fn clean(name: &'static str, v: &str) -> Result<Option<String>, SecretsError> {
    let v = v.trim();
    if v.chars().any(char::is_control) {
        return Err(SecretsError::InvalidToken(name));
    }
    Ok((!v.is_empty()).then(|| v.to_string()))
}

// Manual impl so tokens never reach logs through `Debug`.
impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |t: &Option<String>| {
            if t.is_some() {
                "Some(<redacted>)"
            } else {
                "None"
            }
        };
        f.debug_struct("Secrets")
            .field(
                "raindrop_token",
                &format_args!("{}", show(&self.raindrop_token)),
            )
            .field(
                "github_token",
                &format_args!("{}", show(&self.github_token)),
            )
            .field("api_token", &format_args!("{}", show(&self.api_token)))
            .field("llm_api_key", &format_args!("{}", show(&self.llm_api_key)))
            .field(
                "openalex_api_key",
                &format_args!("{}", show(&self.openalex_api_key)),
            )
            .field(
                "brave_api_key",
                &format_args!("{}", show(&self.brave_api_key)),
            )
            .field(
                "tavily_api_key",
                &format_args!("{}", show(&self.tavily_api_key)),
            )
            .field(
                "marginalia_api_key",
                &format_args!("{}", show(&self.marginalia_api_key)),
            )
            .field(
                "stackexchange_key",
                &format_args!("{}", show(&self.stackexchange_key)),
            )
            .finish()
    }
}

impl Secrets {
    fn slot(&mut self, key: SecretKey) -> &mut Option<String> {
        match key {
            SecretKey::Raindrop => &mut self.raindrop_token,
            SecretKey::Github => &mut self.github_token,
            SecretKey::ApiToken => &mut self.api_token,
            SecretKey::LlmApiKey => &mut self.llm_api_key,
            SecretKey::OpenalexApiKey => &mut self.openalex_api_key,
            SecretKey::Brave => &mut self.brave_api_key,
            SecretKey::Tavily => &mut self.tavily_api_key,
            SecretKey::Marginalia => &mut self.marginalia_api_key,
            SecretKey::StackExchange => &mut self.stackexchange_key,
        }
    }

    fn normalize(&mut self) -> Result<(), SecretsError> {
        for (name, t) in [
            ("raindrop_token", &mut self.raindrop_token),
            ("github_token", &mut self.github_token),
            ("api_token", &mut self.api_token),
            ("llm_api_key", &mut self.llm_api_key),
            ("openalex_api_key", &mut self.openalex_api_key),
            ("brave_api_key", &mut self.brave_api_key),
            ("tavily_api_key", &mut self.tavily_api_key),
            ("marginalia_api_key", &mut self.marginalia_api_key),
            ("stackexchange_key", &mut self.stackexchange_key),
        ] {
            if let Some(v) = t.take() {
                *t = clean(name, &v)?;
            }
        }
        Ok(())
    }
}

/// No variant ever carries a token value.
#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    #[error("credentials I/O error: {0}")]
    Io(String),
    #[error("{} is readable by group or others (mode {mode:o}); run: chmod 600 {}", path.display(), path.display())]
    InsecurePermissions { path: PathBuf, mode: u32 },
    #[error("{} is readable by other users; restrict its ACL to your user (for example: icacls \"{}\" /inheritance:r /grant:r \"%USERNAME%:F\")", path.display(), path.display())]
    InsecureAcl { path: PathBuf },
    #[error("{} is a symlink; refusing to follow it", path.display())]
    Symlink { path: PathBuf },
    #[error("credentials file is not valid: {0}")]
    Parse(String),
    #[error("{} is not a regular file", path.display())]
    NotRegularFile { path: PathBuf },
    #[error("{0} contains control characters")]
    InvalidToken(&'static str),
    #[error("token is empty")]
    Empty,
}

fn io_err(e: &std::io::Error) -> SecretsError {
    SecretsError::Io(e.kind().to_string())
}

pub fn secrets_path(config_dir: &Path) -> PathBuf {
    config_dir.join(FILE_NAME)
}

/// Loads the file, then lets `FURROWLY_*_TOKEN` env vars override it.
pub fn load_secrets(path: &Path) -> Result<Secrets, SecretsError> {
    load_secrets_with(path, &|name| std::env::var(name).ok())
}

/// As [`load_secrets`] with an injectable env getter (tests must not mutate process env).
pub fn load_secrets_with(
    path: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Secrets, SecretsError> {
    let mut secrets = read_file(path)?;
    for key in [
        SecretKey::Raindrop,
        SecretKey::Github,
        SecretKey::ApiToken,
        SecretKey::LlmApiKey,
        SecretKey::OpenalexApiKey,
        SecretKey::Brave,
        SecretKey::Tavily,
        SecretKey::Marginalia,
        SecretKey::StackExchange,
    ] {
        if let Some(v) = env(key.env_name())
            .map(|v| clean(key.env_name(), &v))
            .transpose()?
            .flatten()
        {
            *secrets.slot(key) = Some(v);
        }
    }
    Ok(secrets)
}

/// The HTTP listener's API token: `FURROWLY_API_TOKEN` wins without reading the credentials
/// file, so a malformed stored file cannot block an explicitly supplied token.
pub fn load_api_token_with(
    path: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, SecretsError> {
    let name = SecretKey::ApiToken.env_name();
    if let Some(v) = env(name).map(|v| clean(name, &v)).transpose()?.flatten() {
        return Ok(Some(v));
    }
    Ok(read_file(path)?.api_token)
}

/// Missing file is not an error. Symlinks and group/world-readable files are refused.
fn read_file(path: &Path) -> Result<Secrets, SecretsError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Secrets::default()),
        Err(e) => return Err(io_err(&e)),
    };
    if meta.file_type().is_symlink() {
        return Err(SecretsError::Symlink { path: path.into() });
    }
    // Checked before open: opening a FIFO would block.
    if !meta.is_file() {
        return Err(SecretsError::NotRegularFile { path: path.into() });
    }
    let mut file = File::open(path).map_err(|e| io_err(&e))?;
    // fstat the opened handle so the permission check applies to what we read.
    let meta = file.metadata().map_err(|e| io_err(&e))?;
    if !meta.is_file() {
        return Err(SecretsError::NotRegularFile { path: path.into() });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(SecretsError::InsecurePermissions {
                path: path.into(),
                mode,
            });
        }
    }
    #[cfg(windows)]
    if !win_acl::is_dacl_owner_only(&file).map_err(|e| io_err(&e))? {
        return Err(SecretsError::InsecureAcl { path: path.into() });
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| io_err(&e))?;
    // toml's own error text quotes the offending source line, which may hold a token.
    let mut secrets: Secrets = toml::from_str(&text).map_err(|e| {
        let line = e.span().map_or(0, |s| {
            text[..s.start.min(text.len())].matches('\n').count() + 1
        });
        SecretsError::Parse(format!("invalid TOML near line {line}"))
    })?;
    secrets.normalize()?;
    Ok(secrets)
}

/// Stores one token (trimmed), keeping the other. Atomic: temp file in the same
/// directory (0600 from creation on Unix), fsync, rename.
///
/// The whole read-modify-write holds an exclusive lock on the sibling `credentials.toml.lock`
/// file, so concurrent saves in different processes cannot lose each other's updates. A crash
/// between temp creation and rename leaves a `.credentials.toml.*.tmp` file behind; it is 0600
/// and holds a token, and is removed best-effort on every failure path inside this function.
pub fn save_secret(path: &Path, key: SecretKey, value: &str) -> Result<(), SecretsError> {
    let value = clean("token", value)?.ok_or(SecretsError::Empty)?;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    create_private_dir(dir)?;
    let _lock = lock_credentials(dir)?;
    let mut secrets = read_file(path)?;
    *secrets.slot(key) = Some(value);
    let text = toml::to_string(&FileRepr {
        raindrop_token: secrets.raindrop_token.as_deref(),
        github_token: secrets.github_token.as_deref(),
        api_token: secrets.api_token.as_deref(),
        llm_api_key: secrets.llm_api_key.as_deref(),
        openalex_api_key: secrets.openalex_api_key.as_deref(),
        brave_api_key: secrets.brave_api_key.as_deref(),
        tavily_api_key: secrets.tavily_api_key.as_deref(),
        marginalia_api_key: secrets.marginalia_api_key.as_deref(),
        stackexchange_key: secrets.stackexchange_key.as_deref(),
    })
    .map_err(|_| SecretsError::Parse("cannot serialize".into()))?;

    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let tmp = dir.join(format!(
        ".{FILE_NAME}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = write_private(&tmp, text.as_bytes()).and_then(|()| fs::rename(&tmp, path));
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(&e));
    }
    Ok(())
}

fn lock_credentials(dir: &Path) -> Result<File, SecretsError> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(dir.join(format!("{FILE_NAME}.lock")))
        .map_err(|e| io_err(&e))?;
    file.lock().map_err(|e| io_err(&e))?;
    Ok(file)
}

fn write_private(tmp: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_GENERIC_WRITE, READ_CONTROL, WRITE_DAC,
        };
        opts.access_mode(FILE_GENERIC_WRITE | WRITE_DAC | READ_CONTROL);
    }
    let mut f = opts.open(tmp)?;
    #[cfg(windows)]
    win_acl::set_owner_only_dacl(&f)?;
    f.write_all(bytes)?;
    f.sync_all()
}

fn create_private_dir(dir: &Path) -> Result<(), SecretsError> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir).map_err(|e| io_err(&e))
}

#[cfg(windows)]
mod win_acl {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_SUCCESS, GENERIC_ALL, GENERIC_READ, HANDLE, HLOCAL, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GetSecurityInfo, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SET_ACCESS,
        SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
        TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CopySid,
        CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
        GetLengthSid, GetTokenInformation, INHERIT_ONLY_ACE, IsValidSid, NO_INHERITANCE,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_MAX_SID_SIZE,
        TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_READ_DATA};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_ALLOWED_OBJECT_ACE_TYPE: u8 = 5;
    const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 9;
    const ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE: u8 = 11;

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct LocalFreeGuard(*mut c_void);
    impl Drop for LocalFreeGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0 as HLOCAL);
                }
            }
        }
    }

    fn current_user_sid() -> io::Result<Vec<u8>> {
        let mut token: HANDLE = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _token = HandleGuard(token);

        let mut needed: u32 = 0;
        unsafe {
            GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
        let src: PSID = user.User.Sid;
        if unsafe { IsValidSid(src) } == 0 {
            return Err(io::Error::other("current user SID is invalid"));
        }
        let sid_len = unsafe { GetLengthSid(src) };
        let mut out = vec![0u8; sid_len as usize];
        if unsafe { CopySid(sid_len, out.as_mut_ptr().cast(), src) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(out)
    }

    fn system_sid() -> io::Result<Vec<u8>> {
        well_known_sid(WinLocalSystemSid)
    }

    /// `BUILTIN\Administrators` (S-1-5-32-544), treated like `root` on Unix.
    fn administrators_sid() -> io::Result<Vec<u8>> {
        well_known_sid(WinBuiltinAdministratorsSid)
    }

    fn well_known_sid(
        kind: windows_sys::Win32::Security::WELL_KNOWN_SID_TYPE,
    ) -> io::Result<Vec<u8>> {
        let mut len = SECURITY_MAX_SID_SIZE;
        let mut buf = vec![0u8; len as usize];
        if unsafe { CreateWellKnownSid(kind, null_mut(), buf.as_mut_ptr().cast(), &mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(len as usize);
        Ok(buf)
    }

    fn explicit_access_for_sid(sid: &mut [u8], trustee_type: i32) -> EXPLICIT_ACCESS_W {
        EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: SET_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: trustee_type,
                ptstrName: sid.as_mut_ptr().cast::<u16>(),
            },
        }
    }

    /// Replaces the file's DACL with a protected DACL granting full access only
    /// to the current user and Local System, stripping all inherited ACEs.
    pub(super) fn set_owner_only_dacl(file: &File) -> io::Result<()> {
        let mut user = current_user_sid()?;
        let mut system = system_sid()?;
        let entries = [
            explicit_access_for_sid(&mut user, TRUSTEE_IS_USER),
            explicit_access_for_sid(&mut system, TRUSTEE_IS_WELL_KNOWN_GROUP),
        ];
        let mut new_dacl: *mut ACL = null_mut();
        let err = unsafe {
            SetEntriesInAclW(
                entries.len() as u32,
                entries.as_ptr(),
                null(),
                &mut new_dacl,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let _dacl = LocalFreeGuard(new_dacl.cast());

        let err = unsafe {
            SetSecurityInfo(
                file.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new_dacl,
                null(),
            )
        };
        if err != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        Ok(())
    }

    /// Returns `true` only when the file has a non-null DACL and no ACE grants
    /// read access to any principal other than the current user, Local System or
    /// `BUILTIN\Administrators`. Administrators is allowed on load because a
    /// file written by an older version inherits it from its parent directory,
    /// and members of that group can already take ownership of the file.
    pub(super) fn is_dacl_owner_only(file: &File) -> io::Result<bool> {
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let err = unsafe {
            GetSecurityInfo(
                file.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let _sd = LocalFreeGuard(sd);
        // A NULL DACL grants unrestricted access to everyone.
        if dacl.is_null() {
            return Ok(false);
        }
        let mut info = ACL_SIZE_INFORMATION::default();
        if unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut user = current_user_sid()?;
        let mut system = system_sid()?;
        let mut admins = administrators_sid()?;
        let user_sid: PSID = user.as_mut_ptr().cast();
        let sys_sid: PSID = system.as_mut_ptr().cast();
        let admins_sid: PSID = admins.as_mut_ptr().cast();
        let read_mask = FILE_READ_DATA | GENERIC_READ | GENERIC_ALL;

        for i in 0..info.AceCount {
            let mut ace_ptr: *mut c_void = null_mut();
            if unsafe { GetAce(dacl, i, &mut ace_ptr) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let header = unsafe { &*(ace_ptr.cast::<ACE_HEADER>()) };
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
                continue;
            }
            match header.AceType {
                ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE => {
                    let ace = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
                    if ace.Mask & read_mask != 0 {
                        let ace_sid: PSID = (&raw const ace.SidStart).cast_mut().cast();
                        let is_owner = unsafe { EqualSid(ace_sid, user_sid) } != 0;
                        let is_system = unsafe { EqualSid(ace_sid, sys_sid) } != 0;
                        let is_admins = unsafe { EqualSid(ace_sid, admins_sid) } != 0;
                        if !is_owner && !is_system && !is_admins {
                            return Ok(false);
                        }
                    }
                }
                ACCESS_ALLOWED_OBJECT_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => {
                    return Ok(false);
                }
                _ => {}
            }
        }
        Ok(true)
    }

    #[cfg(test)]
    pub(super) fn grant_everyone_read(path: &std::path::Path) -> io::Result<()> {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Security::Authorization::GRANT_ACCESS;
        use windows_sys::Win32::Security::WinWorldSid;
        use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_READ, READ_CONTROL, WRITE_DAC};

        let file = OpenOptions::new()
            .read(true)
            .access_mode(READ_CONTROL | WRITE_DAC)
            .open(path)?;
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let err = unsafe {
            GetSecurityInfo(
                file.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let _sd = LocalFreeGuard(sd);

        let mut len = SECURITY_MAX_SID_SIZE;
        let mut world = vec![0u8; len as usize];
        if unsafe {
            CreateWellKnownSid(WinWorldSid, null_mut(), world.as_mut_ptr().cast(), &mut len)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        world.truncate(len as usize);

        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_GENERIC_READ,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: world.as_mut_ptr().cast::<u16>(),
            },
        };
        let mut new_dacl: *mut ACL = null_mut();
        let err = unsafe { SetEntriesInAclW(1, &ea, dacl, &mut new_dacl) };
        if err != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let _new_dacl = LocalFreeGuard(new_dacl.cast());

        let err = unsafe {
            SetSecurityInfo(
                file.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new_dacl,
                null(),
            )
        };
        if err != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_keys_round_trip_and_env_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.toml");
        for key in [
            SecretKey::Brave,
            SecretKey::Tavily,
            SecretKey::Marginalia,
            SecretKey::StackExchange,
        ] {
            save_secret(&path, key, " file-key ").unwrap();
        }
        let got = load_secrets_with(&path, &|name| {
            (name == "FURROWLY_TAVILY_API_KEY").then(|| " env-key ".into())
        })
        .unwrap();
        assert_eq!(got.brave_api_key.as_deref(), Some("file-key"));
        assert_eq!(got.tavily_api_key.as_deref(), Some("env-key"));
        assert_eq!(got.marginalia_api_key.as_deref(), Some("file-key"));
        assert_eq!(got.stackexchange_key.as_deref(), Some("file-key"));
        assert!(!format!("{got:?}").contains("key\""));
    }
    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn secrets_with(tok: &str) -> Secrets {
        Secrets {
            raindrop_token: Some(tok.into()),
            github_token: Some(tok.into()),
            api_token: Some(tok.into()),
            llm_api_key: Some(tok.into()),
            openalex_api_key: Some(tok.into()),
            ..Secrets::default()
        }
    }

    #[cfg(unix)]
    fn mode_of(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    fn chmod(p: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn save_creates_0600_in_0700_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(&tmp.path().join("new/dir"));
        save_secret(&path, SecretKey::Raindrop, "tok_123").unwrap();
        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(mode_of(path.parent().unwrap()), 0o700);
        let loaded = load_secrets_with(&path, &no_env).unwrap();
        assert_eq!(loaded.raindrop_token.as_deref(), Some("tok_123"));
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_group_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        fs::write(&path, "raindrop_token = \"tok_secret\"\n").unwrap();
        chmod(&path, 0o640);
        let err = load_secrets_with(&path, &no_env).unwrap_err();
        assert!(matches!(
            err,
            SecretsError::InsecurePermissions { mode: 0o640, .. }
        ));
        let msg = err.to_string();
        assert!(msg.contains("chmod 600") && msg.contains("credentials.toml"));
        assert!(!msg.contains("tok_secret"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real.toml");
        fs::write(&real, "").unwrap();
        let link = secrets_path(tmp.path());
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            load_secrets_with(&link, &no_env),
            Err(SecretsError::Symlink { .. })
        ));
        assert!(matches!(
            save_secret(&link, SecretKey::Github, "x"),
            Err(SecretsError::Symlink { .. })
        ));
    }

    #[test]
    fn env_overrides_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        save_secret(&path, SecretKey::Raindrop, "from_file").unwrap();
        save_secret(&path, SecretKey::Github, "gh_file").unwrap();
        let env = |name: &str| match name {
            "FURROWLY_RAINDROP_TOKEN" => Some("from_env".to_string()),
            "FURROWLY_GITHUB_TOKEN" => Some(String::new()), // empty = unset
            _ => None,
        };
        let s = load_secrets_with(&path, &env).unwrap();
        assert_eq!(s.raindrop_token.as_deref(), Some("from_env"));
        assert_eq!(s.github_token.as_deref(), Some("gh_file"));
    }

    #[test]
    fn debug_redacts() {
        let s = secrets_with("tok_123");
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("tok_123"));
        assert!(dbg.contains("Some(<redacted>)"));
        assert!(format!("{:?}", Secrets::default()).contains("None"));
    }

    #[test]
    fn missing_file_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let s = load_secrets_with(&secrets_path(tmp.path()), &no_env).unwrap();
        assert_eq!(s, Secrets::default());
    }

    #[test]
    fn save_keeps_other_key_and_trims() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        save_secret(&path, SecretKey::Raindrop, "  r_tok\n").unwrap();
        save_secret(&path, SecretKey::Github, "g_tok").unwrap();
        let s = load_secrets_with(&path, &no_env).unwrap();
        assert_eq!(s.raindrop_token.as_deref(), Some("r_tok"));
        assert_eq!(s.github_token.as_deref(), Some("g_tok"));
        let mut names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["credentials.toml", "credentials.toml.lock"],
            "temp file left behind or lock missing: {names:?}"
        );
    }

    #[test]
    fn concurrent_saves_keep_both_keys() {
        use std::sync::{Arc, Barrier};
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        let barrier = Arc::new(Barrier::new(2));
        let rounds = 25;
        std::thread::scope(|scope| {
            let raindrop = {
                let path = path.clone();
                let barrier = barrier.clone();
                scope.spawn(move || {
                    for i in 0..rounds {
                        barrier.wait();
                        save_secret(&path, SecretKey::Raindrop, &format!("r{i}")).unwrap();
                    }
                })
            };
            let github = {
                let path = path.clone();
                let barrier = barrier.clone();
                scope.spawn(move || {
                    for i in 0..rounds {
                        barrier.wait();
                        save_secret(&path, SecretKey::Github, &format!("g{i}")).unwrap();
                    }
                })
            };
            raindrop.join().unwrap();
            github.join().unwrap();
        });
        let s = load_secrets_with(&path, &no_env).unwrap();
        let (r, g) = (format!("r{}", rounds - 1), format!("g{}", rounds - 1));
        assert_eq!(s.raindrop_token.as_deref(), Some(r.as_str()));
        assert_eq!(s.github_token.as_deref(), Some(g.as_str()));
    }

    #[test]
    fn save_rejects_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        assert!(matches!(
            save_secret(&path, SecretKey::Raindrop, " \n"),
            Err(SecretsError::Empty)
        ));
        assert!(!path.exists());
    }

    #[test]
    fn unknown_keys_ignored_and_empty_token_unset() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        fs::write(
            &path,
            "future = 1\nraindrop_token = \"\"\ngithub_token = \"g\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        chmod(&path, 0o600);
        let s = load_secrets_with(&path, &no_env).unwrap();
        assert_eq!(s.raindrop_token, None);
        assert_eq!(s.github_token.as_deref(), Some("g"));
    }

    #[test]
    fn parse_error_never_echoes_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        fs::write(&path, "raindrop_token = \"tok_leak\" oops\n").unwrap();
        #[cfg(unix)]
        chmod(&path, 0o600);
        let err = load_secrets_with(&path, &no_env).unwrap_err();
        assert!(matches!(err, SecretsError::Parse(_)));
        assert!(!format!("{err} {err:?}").contains("tok_leak"));
    }

    #[test]
    fn tokens_trimmed_on_load() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        fs::write(&path, "raindrop_token = \"  r \"\n").unwrap();
        #[cfg(unix)]
        chmod(&path, 0o600);
        let env = |n: &str| (n == "FURROWLY_GITHUB_TOKEN").then(|| " g\t".to_string());
        let s = load_secrets_with(&path, &env).unwrap();
        assert_eq!(s.raindrop_token.as_deref(), Some("r"));
        assert_eq!(s.github_token.as_deref(), Some("g"));
    }

    #[test]
    fn control_characters_rejected_without_echo() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        for bad in ["tok\nen_x", "tok\ren_x", "tok\0en_x"] {
            let err = save_secret(&path, SecretKey::Raindrop, bad).unwrap_err();
            assert!(matches!(err, SecretsError::InvalidToken(_)));
            assert!(!format!("{err} {err:?}").contains("en_x"));
        }
        assert!(!path.exists());
        // From a file (TOML escape yields a real newline) and from env.
        fs::write(&path, "github_token = \"tok\\nen_x\"\n").unwrap();
        #[cfg(unix)]
        chmod(&path, 0o600);
        let err = load_secrets_with(&path, &no_env).unwrap_err();
        assert!(matches!(err, SecretsError::InvalidToken("github_token")));
        assert!(!format!("{err} {err:?}").contains("en_x"));
        let env = |n: &str| (n == "FURROWLY_RAINDROP_TOKEN").then(|| "a\nb".to_string());
        assert!(matches!(
            load_secrets_with(&secrets_path(&tmp.path().join("none")), &env),
            Err(SecretsError::InvalidToken("FURROWLY_RAINDROP_TOKEN"))
        ));
    }

    #[test]
    fn api_token_round_trips_and_is_redacted() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        save_secret(&path, SecretKey::ApiToken, "api_tok_123").unwrap();
        save_secret(&path, SecretKey::LlmApiKey, "llm_key_456").unwrap();
        let s = load_secrets_with(&path, &no_env).unwrap();
        assert_eq!(s.api_token.as_deref(), Some("api_tok_123"));
        assert_eq!(s.llm_api_key.as_deref(), Some("llm_key_456"));
        let dbg = format!("{s:?}");
        assert!(dbg.contains("api_token: Some(<redacted>)"), "{dbg}");
        assert!(!dbg.contains("api_tok_123"), "{dbg}");
        assert!(!dbg.contains("llm_key_456"), "{dbg}");
    }

    #[test]
    fn openalex_key_round_trips_and_is_redacted() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        save_secret(&path, SecretKey::OpenalexApiKey, "oa_key_789").unwrap();
        save_secret(&path, SecretKey::Github, "gh_tok").unwrap();
        let s = load_secrets_with(&path, &no_env).unwrap();
        assert_eq!(s.openalex_api_key.as_deref(), Some("oa_key_789"));
        assert_eq!(s.github_token.as_deref(), Some("gh_tok"));
        let dbg = format!("{s:?}");
        assert!(dbg.contains("openalex_api_key: Some(<redacted>)"), "{dbg}");
        assert!(!dbg.contains("oa_key_789"), "{dbg}");
        let env = |name: &str| (name == "FURROWLY_OPENALEX_API_KEY").then(|| "oa_env".to_string());
        let s = load_secrets_with(&path, &env).unwrap();
        assert_eq!(s.openalex_api_key.as_deref(), Some("oa_env"));
    }

    #[test]
    fn env_overrides_api_token() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        save_secret(&path, SecretKey::ApiToken, "from_file").unwrap();
        save_secret(&path, SecretKey::LlmApiKey, "llm_file").unwrap();
        let env = |name: &str| match name {
            "FURROWLY_API_TOKEN" => Some("from_env".to_string()),
            "FURROWLY_LLM_API_KEY" => Some(String::new()), // empty = unset
            _ => None,
        };
        let s = load_secrets_with(&path, &env).unwrap();
        assert_eq!(s.api_token.as_deref(), Some("from_env"));
        assert_eq!(s.llm_api_key.as_deref(), Some("llm_file"));
    }

    #[cfg(windows)]
    #[test]
    fn save_sets_owner_only_dacl_and_load_rejects_everyone_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        save_secret(&path, SecretKey::Raindrop, "tok_win").unwrap();
        let file = File::open(&path).unwrap();
        assert!(win_acl::is_dacl_owner_only(&file).unwrap());
        drop(file);
        let loaded = load_secrets_with(&path, &no_env).unwrap();
        assert_eq!(loaded.raindrop_token.as_deref(), Some("tok_win"));

        // Grant Everyone read access; load must refuse the file without leaking the token.
        win_acl::grant_everyone_read(&path).unwrap();
        let err = load_secrets_with(&path, &no_env).unwrap_err();
        assert!(matches!(err, SecretsError::InsecureAcl { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("credentials.toml") && msg.contains("icacls"));
        assert!(!msg.contains("tok_win"));
    }

    #[cfg(unix)]
    #[test]
    fn fifo_is_refused_without_hanging() {
        let tmp = tempfile::tempdir().unwrap();
        let path = secrets_path(tmp.path());
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            eprintln!("mkfifo unavailable; skipping");
            return;
        }
        assert!(matches!(
            load_secrets_with(&path, &no_env),
            Err(SecretsError::NotRegularFile { .. })
        ));
        assert!(matches!(
            save_secret(&path, SecretKey::Raindrop, "x"),
            Err(SecretsError::NotRegularFile { .. })
        ));
    }
}
