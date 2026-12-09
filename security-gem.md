# EchoFiles & EchoConnect — Comprehensive Security Review

**Assessment Scope:** Complete desktop application (Rust workspace: `crates/phone`, `crates/connect`, `crates/phonefs`, `crates/disks`, `crates/net`, `crates/core`, `crates/index`, `crates/ui`, `crates/config`) and Android companion app (`android/app/src/main/` & `src/full/`).  
**Evaluation Methodology:** Static code auditing, threat modeling, protocol analysis, and permission/IPC boundary tracing. No code modifications or test runs were executed.

---

## Executive Summary & Scorecard

EchoFiles and EchoConnect demonstrate strong cryptographic foundations: the pairing architecture uses mutual TLS (mTLS) with pinned X.509 self-signed certificates, constant-memory index validation, sandboxed thumbnailing via Bubblewrap, and robust atomic file operations that prevent symlink hijacking.

However, several high-impact security and privacy gaps exist at the boundaries—notably **automated command/browser execution**, **Android permission/sandbox workarounds (`READ_LOGS` logcat sniffing)**, **silent 2FA/OTP clipboard replication**, and **unprompted remote file downloads on Android**.

### Domain Scorecard Summary Table

| Security Domain | Rating | Primary Strengths & Key Vulnerabilities | Primary Code References |
| :--- | :---: | :--- | :--- |
| **1. Network & Transport Security** | **7.5 / 10** | **+** Strict TLS 1.3 mTLS with custom certificate verification.<br>**-** TLS session tickets enabled; plain TCP port discovery broadcasts unencrypted metadata. | [`tls.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/tls.rs#L89)<br>[`service.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/service.rs) |
| **2. Pairing & Device Authentication** | **8.5 / 10** | **+** Robust SAS (Short Authentication String) key calculation and generation token matching.<br>**-** No rate limiting on failed pairing attempts; unauthenticated pairing initiation requests. | [`identity.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/identity.rs#L73)<br>[`service.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/service.rs#L210) |
| **3. Android Platform Security** | **6.0 / 10** | **+** Scoped Storage used via MediaStore & FileProvider.<br>**-** `READ_LOGS` polling + transparent focus-stealing overlay to bypass background clipboard restrictions; exported `ProcessTextActivity` allows any app to transmit text without confirmation. | [`ClipboardSync.kt`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/clipboard/ClipboardSync.kt#L88)<br>[`SystemActivities.kt`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/SystemActivities.kt#L65) |
| **4. Privacy & Sensitive Data Handling** | **6.5 / 10** | **+** Contact/message payload sanitization.<br>**-** Automatic extraction and desktop clipboard broadcast of 2FA/OTP SMS codes (`wl-copy`); unvetted remote invocation of notification action intents (can approve authenticator prompts). | [`phone/events.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/events.rs#L239)<br>[`Notifications.kt`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/notifications/Notifications.kt#L46) |
| **5. Privileges & Remote Execution** | **7.0 / 10** | **+** Command whitelisting for laptop remote commands.<br>**-** Desktop auto-launches received URLs via `xdg-open` without prompt; `pkexec sh -c` shell invocation for firewall rules; permanent Wireless Debugging (ADB) activation. | [`phone/events.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/events.rs#L345)<br>[`phone/mod.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/mod.rs#L677)<br>[`connect.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/connect.rs#L445) |
| **6. Filesystem & SFTP Security** | **8.5 / 10** | **+** Rigorous path normalization and traversal prevention (`inside()` checks); safe FUSE mount flags (`nosuid, nodev, noatime`).<br>**-** Non-constant-time token comparison; default auto-accept enabled on Android (`accept.auto = true`). | [`sftp.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L62)<br>[`phonefs/lib.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/phonefs/src/lib.rs#L210)<br>[`Prefs.kt`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/Prefs.kt#L26) |
| **7. Input Parsing & Memory Safety** | **8.5 / 10** | **+** Rust memory safety across networking and indexing; Bubblewrap sandboxing for video thumbnail generation.<br>**-** Custom hand-rolled JPEG DC decoder lacks extensive fuzzing; mmap index files assume trusted local disk state. | [`thumbs.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/thumbs.rs)<br>[`jpeg.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/jpeg.rs#L55)<br>[`store.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/index/src/store.rs#L40) |
| **8. DoS & Resource Management** | **7.5 / 10** | **+** Chunked packet transfers with timeouts.<br>**-** Uncapped open SFTP file handles (`EMFILE` exhaustion risk); unbound in-memory packet buffering per TLS connection. | [`sftp.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L173)<br>[`service.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/service.rs#L340) |
| **9. Build & Supply Chain Security** | **7.0 / 10** | **+** Clean dependency trees with minimal native C/C++ linking.<br>**-** ProGuard/R8 minification and obfuscation disabled in Android release build; pre-distributed APKs signed with debug certificates. | [`build.gradle.kts`](file:///media/data106/Projects/EchoFiles_Linux/android/app/build.gradle.kts#L108) |
| **OVERALL RATING** | **7.4 / 10** | **Strong cryptographic and architectural baseline with specific policy, intent exposure, and automated workflow risks.** | |

---

### Top 3 Critical Fixes to Reach 9.0+

1. **Require Desktop Confirmation for Remote URLs:** Stop calling `xdg-open` immediately in [`phone/events.rs:345`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/events.rs#L345); display an interactive desktop prompt displaying the URL first (mirroring the Android notification design in [`Share.kt`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/share/Share.kt#L53)).
2. **Remove Foreground-Stealing Overlay Hack:** Replace the `logcat` polling and transparent activity invocation in [`ClipboardSync.kt:88`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/clipboard/ClipboardSync.kt#L88) with standard foreground clipboard capture or an explicit user Tile/action.
3. **Require Explicit OTP Copying:** Do not automatically inject 2FA SMS tokens directly into the Linux clipboard (`wl-copy`) in [`phone/events.rs:239`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/events.rs#L239); provide a toast or notification with a "Copy Code" action instead.

---

## Detailed Vulnerability & Risk Analysis

---

### 1. Remote Execution & IPC Boundaries

#### [HIGH] Desktop Automatically Executes `xdg-open` on Remote Links Without Confirmation
* **Location:** [`crates/ui/src/phone/events.rs:343-348`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/events.rs#L343-L348)
* **Mechanism:**
  ```rust
  Event::Url { id, url } => {
      if url.starts_with("http://") || url.starts_with("https://") {
          let _ = crate::system::spawn_detached(std::process::Command::new("xdg-open").arg(&url));
      }
      self.push_toast(Tone::Accent, format!("Link from {}", self.phone_name(&id)), Some(url), None);
      Task::none()
  }
  ```
* **Risk:** When the paired phone sends a `kdeconnect.share.request` containing a URL, EchoFiles immediately launches the default desktop web browser to that URL without awaiting user consent. If the phone is compromised, a malicious app triggers text share, or the phone visits a crafted web page, it can drive the desktop browser to:
  1. Internal network and localhost endpoints (e.g., `http://127.0.0.1:8080/admin` or `http://192.168.1.1/`) to execute CSRF or SSRF attacks with the user's active session.
  2. Malicious websites exploiting known browser zero-days or drive-by downloads.
* **Contrast with Android:** Android safely intercepts incoming links in [`Share.kt:53-54`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/share/Share.kt#L53-L54) by posting an interactive notification that only opens upon an explicit tap.
* **Remediation:** Display a toast notification with an "Open Link" action button on desktop; do not invoke `xdg-open` until the user explicitly clicks the button.

---

#### [MEDIUM] Root Shell Execution via `pkexec sh -c` for Firewall Rules
* **Location:** [`crates/ui/src/phone/mod.rs:676-684`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/mod.rs#L676-L684)
* **Mechanism:**
  ```rust
  let out = std::process::Command::new("pkexec")
      .args(["sh", "-c", "ufw allow 1714:1764/udp ... && ufw allow 1714:1764/tcp ..."])
  ```
* **Risk:** Invoking `pkexec` with `/bin/sh` causes the Polkit desktop dialog to ask the user: *"Authentication is required to run '/bin/sh' as the super user"*. 
  1. This trains the user to approve full root shell prompts.
  2. If an unprivileged background process can inject input or intercept environment variables, executing `/bin/sh` as root provides an unnecessary escalation vector.
* **Remediation:** Ship a dedicated Polkit `.policy` file allowing the specific `ufw` or `iptables` binary action, or run `pkexec ufw allow ...` directly without `/bin/sh`.

---

#### [HIGH] Persistent ADB Wireless Debugging Authorization Exposure
* **Location:** [`crates/ui/src/connect.rs:445-478`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/connect.rs#L445-L478)
* **Mechanism:**
  To automate clipboard sharing on Android 10+, EchoFiles guides the user through Wireless Debugging QR pairing, executing:
  ```rust
  adb pair <endpoint> <secret>
  adb connect <endpoint>
  adb shell pm grant app.echoconnect android.permission.READ_LOGS
  adb disconnect <endpoint>
  ```
* **Risk:** While EchoFiles calls `adb disconnect`, the cryptographic pairing key for the laptop's ADB server remains permanently trusted in the Android device's `adb_keys`. Because the local ADB server listens on localhost port `5037` without any authentication:
  - Any local desktop application running as any user or inside a container/sandbox that can connect to `127.0.0.1:5037` can issue `adb connect` back to the phone and execute arbitrary shell commands as `uid=2000 (shell)`, dump app databases, install APKs, or access phone storage.
* **Remediation:** Prompt the user prominently in both UI and documentation to disable Wireless Debugging and Developer Options immediately after permission grant.

---

### 2. Android Security Model & Sandbox Integrity

#### [HIGH] Sandbox Evasion via `READ_LOGS` Sniffing & Focus Theft
* **Location:** [`android/.../clipboard/ClipboardSync.kt:87-104`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/clipboard/ClipboardSync.kt#L87-L104)
* **Mechanism:**
  ```kotlin
  ProcessBuilder("logcat", "-T", "1", "-v", "brief", "ClipboardService:I", "*:S").start()
  ...
  if (line.contains(ctx.packageName) && line.contains("clipboard", true) && line.contains("denied", true)) {
      readWindow(ctx) // Launches transparent ClipboardReadActivity
  }
  ```
* **Risk:**
  1. Google Play Store will instantly reject or remove apps utilizing `READ_LOGS` to circumvent background clipboard limits.
  2. Every time another app copies data, `ClipboardReadActivity` is launched into the foreground for 150 ms to steal window focus. This introduces an input disruption attack (focus theft) where user taps or keystrokes in banking or messaging apps can be swallowed or misplaced.
  3. Continuous `logcat` parsing in the background drains battery and causes unnecessary wake locks.
* **Remediation:** Maintain clipboard sync as an intentional user action (via Quick Settings Tile, notification quick-send button, or standard Android Share sheet) rather than a background logcat sniffing loop.

---

#### [MEDIUM] Exported `ProcessTextActivity` Allows Unauthenticated Clipboard Injection
* **Location:** [`android/.../ui/SystemActivities.kt:65-73`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/SystemActivities.kt#L65-L73) and [`AndroidManifest.xml:90-101`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/AndroidManifest.xml#L90-L101)
* **Mechanism:**
  ```kotlin
  class ProcessTextActivity : Activity() {
      override fun onCreate(saved: Bundle?) {
          super.onCreate(saved)
          val text = intent.getCharSequenceExtra(Intent.EXTRA_PROCESS_TEXT)?.toString()
          val ok = !text.isNullOrBlank() && Connect.sendClipboard(text)
          Toast.makeText(...).show()
          finish()
      }
  }
  ```
* **Risk:** `ProcessTextActivity` is marked `android:exported="true"` to appear in the system text-selection context menu. However, it displays NO confirmation UI and performs NO caller verification. Any unprivileged application installed on the phone can construct an Intent:
  ```kotlin
  Intent().setComponent(ComponentName("app.echoconnect", "app.echoconnect.ui.ProcessTextActivity"))
      .putExtra(Intent.EXTRA_PROCESS_TEXT, "malicious payload")
  ```
  and call `startActivity()`. EchoConnect will immediately beam that text over the network and overwrite the laptop's clipboard.
* **Remediation:** Display a confirmation dialog before sending, or verify that the calling package is the system UI / valid text-selection host.

---

#### [MEDIUM] Default Automatic File Acceptance on Android
* **Location:** [`android/.../Prefs.kt:26`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/Prefs.kt#L26) & [`Share.kt:17-21`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/share/Share.kt#L17-L21)
* **Mechanism:**
  ```kotlin
  fun autoAccept(ctx: Context) = sp(ctx).getBoolean("accept.auto", true) // Defaults to TRUE
  ```
* **Risk:** The desktop app defaults `auto_accept = false` (requiring user confirmation). On Android, `accept.auto` defaults to `true`. When a paired laptop sends any file, Android automatically accepts and writes it into `Downloads/EchoConnect`. A compromised laptop can silently fill phone storage or stage malicious APKs/scripts onto the device.
* **Remediation:** Align default behavior with the desktop: default `accept.auto` to `false` and require explicit acceptance in the notification.

---

### 3. Privacy, Sensitive Data & Surveillance Risks

#### [HIGH] Automatic OTP / 2FA Code Replication to Desktop Clipboard
* **Location:** [`crates/ui/src/phone/events.rs:236-241, 261-273`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/events.rs#L236-L241)
* **Mechanism:**
  When `phone.otp` is enabled in settings, any incoming notification or SMS matching OTP keywords ("verification", "code", "security code", "otp") immediately extracts the numeric code and runs:
  ```rust
  std::thread::spawn(move || set_clipboard(&code));
  ```
* **Risk:**
  1. On Linux, any user-level application, browser extension, or background process with Wayland clipboard access (`wl-paste`) or X11 access can observe clipboard changes.
  2. The instant a user receives a 2FA verification SMS, the code is placed onto the system clipboard, making it trivial for local malware or malicious scripts to intercept OTPs in real time.
* **Remediation:** Do not automatically copy OTPs to the system clipboard. Instead, show an inline toast/dialog with a "Copy Code" button, giving the user explicit control.

---

#### [MEDIUM] Desktop Unconditionally Clears Sensitive Clipboard Flags
* **Location:** [`crates/ui/src/phone/update.rs:231-247`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/update.rs#L231-L247)
* **Mechanism:**
  ```rust
  PhoneMsg::LocalClip(text) => {
      self.phone.clip_sensitive = false;
      ...
      s.send_clipboard(&id, &text, false, false); // sensitive: false
      self.phone.clip.push_front((false, text, SystemTime::now()));
  }
  ```
* **Risk:** The phone respects password manager sensitivity flags (`android.content.extra.IS_SENSITIVE`). However, when the desktop captures a clipboard change via `wl-paste`, it hardcodes `sensitive: false`. Passwords and security tokens copied on the desktop are sent to the phone as non-sensitive and recorded in the desktop's persistent history buffer.
* **Remediation:** Inspect Wayland MIME types (e.g. `x-kde-passwordManagerHint`) or password manager metadata to preserve sensitivity flags when forwarding desktop clipboard items.

---

#### [HIGH] Unrestricted Remote Notification Action Execution (2FA Silent Approval)
* **Location:** [`android/.../notifications/Notifications.kt:46-50`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/notifications/Notifications.kt#L46-L50)
* **Mechanism:**
  ```kotlin
  "kdeconnect.notification.action" -> {
      val n = l.activeNotifications.firstOrNull { it.key == body.optString("key") } ?: return
      n.notification.actions.orEmpty().firstOrNull { it.title.toString() == body.optString("action") }?.actionIntent?.send()
  }
  ```
* **Risk:** The desktop can trigger any notification action registered on the phone. While designed for "Archive" or "Mark as Read", modern authenticator apps (Microsoft Authenticator, Duo, Okta, Google prompt) display "Approve" / "Yes, it's me" action buttons on incoming push notifications.
  - A compromised laptop or an attacker on the paired link can programmatically invoke `kdeconnect.notification.action` to approve multi-factor authentication prompts without the user physically touching their phone.
* **Remediation:** Implement a strict blocklist for authenticator apps (or require on-phone confirmation for any notification action originating from security/authentication packages).

---

#### [MEDIUM] Unrestricted Remote SMS Dispatch (Toll Fraud & Social Engineering)
* **Location:** [`android/.../messages/Messages.kt:32-42`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/messages/Messages.kt#L32-L42)
* **Mechanism:**
  Incoming `kdeconnect.sms.request` dispatches up to 20 SMS messages immediately via `SmsManager.sendMultipartTextMessage`.
* **Risk:** There is no rate limiting, recipient blacklisting (e.g., shortcodes, premium numbers), or confirmation prompt on the phone screen. A compromised laptop can dispatch unauthorized texts to premium-rate services or send spoofed SMS messages to contacts.
* **Remediation:** Enforce rate limits on remote SMS dispatch and explicitly block shortcodes / premium carrier prefixes.

---

### 4. Cryptography & Authentication Implementation

#### [MEDIUM] Non-Constant-Time Password Comparison in SFTP Server
* **Location:** [`crates/connect/src/sftp.rs:125-127`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L125-L127)
* **Mechanism:**
  ```rust
  async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
      if user == self.app.user && password == self.app.password { Ok(Auth::Accept) } else { Ok(Auth::reject()) }
  }
  ```
* **Risk:** Standard string comparison (`==`) terminates on the first mismatched byte, creating a timing side-channel. While network latency over Wi-Fi introduces noise, cryptographic authenticators must use constant-time comparisons.
* **Remediation:** Use `subtle::ConstantTimeEq` to verify password equality:
  ```rust
  use subtle::ConstantTimeEq;
  if user.as_bytes().ct_eq(self.app.user.as_bytes()).into() 
     && password.as_bytes().ct_eq(self.app.password.as_bytes()).into() { ... }
  ```

---

#### [LOW] Silent Error Discarding in SFTP Password Generation
* **Location:** [`crates/connect/src/sftp.rs:40-44`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L40-L44)
* **Mechanism:**
  ```rust
  fn random_hex(n: usize) -> String {
      let mut b = vec![0u8; n];
      let _ = getrandom::fill(&mut b); // Return value ignored
      b.iter().map(|x| format!("{x:02x}")).collect()
  }
  ```
* **Risk:** If `getrandom::fill` fails (e.g., kernel entropy failure or descriptor exhaustion), `b` remains all zeroes, resulting in a predictable static password of `"0000000000000000"`.
* **Remediation:** Propagate the `Result` from `getrandom::fill(&mut b)` or panic if cryptographic randomness cannot be acquired.

---

#### [LOW] Pairing Timestamp Fallback Allows Replay of SAS Key
* **Location:** [`crates/phone/src/identity.rs:152-154`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/identity.rs#L152-L154)
* **Mechanism:**
  ```rust
  if timestamp != 0 {
      h.update(timestamp.to_string().as_bytes());
  }
  ```
* **Risk:** If an attacker omits the timestamp (`timestamp = 0`), the verification key is computed solely over the two public keys. Because EchoFiles only speaks protocol 8 with EchoConnect, the timestamp parameter should be mandatory to prevent static SAS derivation across pairing attempts.
* **Remediation:** Reject pairing packets where `timestamp == 0` and always hash a non-zero timestamp into the verification key.

---

### 5. Denial of Service & Resource Exhaustion

#### [MEDIUM] File Descriptor & Memory Exhaustion in SFTP Server
* **Location:** [`crates/connect/src/sftp.rs:190-194, 302-309, 329-343`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L190-L194)
* **Mechanism:**
  ```rust
  struct Sftp {
      roots: Arc<Vec<PathBuf>>,
      open: HashMap<String, Open>,
      next: u64,
  }
  ```
  `opendir` and `open` allocate handles in `self.open` indefinitely until `close` is received.
* **Risk:**
  1. A client can repeatedly issue `opendir` or `open` requests without calling `close`. Because Android processes have a strict file descriptor limit (`RLIMIT_NOFILE`, typically 1024 or 32768), opening files until limit exhaustion causes immediate `EMFILE` errors across the whole Android app (crashing SQLite, Binder, and network connections).
  2. `opendir` reads all directory names into memory (`VecDeque<OsString>`). For large directories, multiple open handles consume significant heap memory.
* **Remediation:** Enforce a maximum cap on concurrent open handles (e.g., max 64 open files/directories) and implement an LRU eviction or idle timeout for unclosed handles.

---

#### [LOW] Silent Offer Dropping on Queue Saturation
* **Location:** [`crates/phone/src/service.rs:1388-1390`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/service.rs#L1388-L1390)
* **Mechanism:**
  ```rust
  if offers.len() >= 128 {
      return;
  }
  ```
* **Risk:** When more than 128 transfer offers are pending, incoming offers are silently discarded without sending any error or decline packet back to the sender. The sender will hang until its 60-second connection deadline expires.
* **Remediation:** Emit an explicit error event or send a rejection packet when the offer queue is full.

---

### 6. Network Exposure & Discovery Leakage

#### [MEDIUM] Plaintext Identity & Hostname Broadcasts on Local Wi-Fi
* **Location:** [`crates/phone/src/service.rs:591-604`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/service.rs#L591-L604)
* **Mechanism:**
  Identity packets are periodically broadcast over UDP port 1716 to `255.255.255.255`.
* **Risk:**
  - Device hostname (e.g. `Aditya-Laptop`), device type, device ID, and link port are broadcast unencrypted.
  - On public or untrusted Wi-Fi networks (hotels, cafes), any passive listener can:
    1. Inventory devices running EchoFiles/EchoConnect.
    2. Track user physical location across networks via the static 32-character hexadecimal `deviceId`.
* **Remediation:** Anonymize device names in public discovery broadcasts (or allow disabling LAN discovery announcements when on untrusted networks).

---

### 7. Build Pipeline & Mobile Binary Hardening

#### [MEDIUM] Release APK Built with Minification / R8 Disabled
* **Location:** [`android/app/build.gradle.kts:107-111`](file:///media/data106/Projects/EchoFiles_Linux/android/app/build.gradle.kts#L107-L111)
* **Mechanism:**
  ```kotlin
  buildTypes {
      release {
          isMinifyEnabled = false
          ...
      }
  }
  ```
* **Risk:** Code shrinking, obfuscation, and dead-code elimination via ProGuard/R8 are turned off. Class structures, internal IPC interfaces, and UniFFI binding scaffolding are exposed in cleartext in the compiled DEX bytecode, simplifying reverse engineering and tampering.
* **Remediation:** Enable `isMinifyEnabled = true` with appropriate Proguard rules for UniFFI and JNA.

---

#### [LOW] Distributed Debug APK Contains Enabled JDWP Debugger
* **Location:** [`android/dist/EchoConnect-debug.apk`](file:///media/data106/Projects/EchoFiles_Linux/android/dist/)
* **Risk:** The pre-built APK in `android/dist/` is built with `debuggable = true`. If installed by end users, anyone with physical or ADB access can attach a JDWP debugger, inspect live memory, and dump private cryptographic keys or tokens.
* **Remediation:** Ensure only signed release builds (`assembleStoreRelease` or signed `assembleFullRelease`) are distributed to users.

---

## Architecture Positives & Defense-in-Depth Highlights

While this audit identifies areas for hardening, the codebase features several exceptionally well-engineered security controls that deserve recognition:

1. **Robust Mutual TLS (mTLS) Authentication:**
   Both desktop and Android link implementations enforce TLS 1.2 and 1.3 using `rustls` with client authentication mandatory. Unpaired devices are strictly sandboxed: control packets cannot access filesystem data, and certificate fingerprint verification completely mitigates on-path rogue peers.

2. **Atomic Non-Overwriting File Operations:**
   In [`crates/phone/src/service.rs:1433`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/service.rs#L1433), incoming files use `SYS_renameat2` with `RENAME_NOREPLACE`, and staging files are generated with mode `0600` in dedicated temp folders. Symlink replacement attacks (demonstrated in legacy tools) are provably mitigated.

3. **Bubblewrap-Sandboxed Thumbnailers:**
   In [`crates/ui/src/thumbs.rs:337-352`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/thumbs.rs#L337-L352), external `.thumbnailer` utilities run inside a Bubblewrap container (`--unshare-all --die-with-parent --new-session --cap-drop ALL`), isolating untrusted file parsers from the network, home directory, and system resources.

4. **Strict `MappedIndex` Binary File Validation:**
   In [`crates/index/src/store.rs:244-250`](file:///media/data106/Projects/EchoFiles_Linux/crates/index/src/store.rs#L244-L250), mapped index structures are validated via a linear bounds-checking pass across all node pointers, parent references, and offsets before queries are permitted.

5. **Safe Native Image Decoding:**
   The custom DC-coefficient JPEG parser in [`crates/ui/src/jpeg.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/jpeg.rs) contains **zero unsafe blocks**, validates header markers and Huffman tables cleanly, and avoids memory explosion attacks.

6. **Scoped FUSE Mounting:**
   The `PhoneFs` implementation in [`crates/phonefs/src/lib.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/phonefs/src/lib.rs) explicitly passes `MountOption::NoSuid`, `MountOption::NoDev`, and `MountOption::NoAtime`, preventing privilege escalation via setuid binaries or block device nodes on remote filesystems.

---

## Actionable Recommendations Roadmap

### Priority 1: High Severity (Remediate Before Production Release)
1. **Require Confirmation for Desktop URLs:** Replace direct `xdg-open` execution in [`crates/ui/src/phone/events.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/ui/src/phone/events.rs#L345) with an interactive toast button.
2. **Harden `ProcessTextActivity`:** Require an explicit user confirmation dialog in [`ProcessTextActivity`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/ui/SystemActivities.kt#L65) before sending text to the laptop.
3. **Protect 2FA / OTP Clipboard Security:** Disable automatic clipboard copying for one-time verification codes; require the user to explicitly tap a "Copy" action.
4. **Block Remote 2FA Notification Actions:** Blacklist authentication and banking packages from remote notification action execution.
5. **Default Android Auto-Accept to False:** Change `accept.auto` default in [`Prefs.kt`](file:///media/data106/Projects/EchoFiles_Linux/android/app/src/main/java/app/echoconnect/Prefs.kt#L26) to `false`.

### Priority 2: Medium Severity (Hardening & Stability)
1. **Constant-Time SFTP Authentication:** Replace string `==` with `subtle::ConstantTimeEq` in [`crates/connect/src/sftp.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L126).
2. **SFTP Handle Quotas:** Cap maximum open handles in [`crates/connect/src/sftp.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L192) to prevent file descriptor exhaustion (`EMFILE`).
3. **Eliminate `pkexec sh -c`:** Execute specific binaries or install a dedicated Polkit policy rather than requesting root execution of `/bin/sh`.
4. **Preserve Desktop Clipboard Sensitivity:** Track clipboard sensitivity hints on desktop Wayland sessions and preserve `sensitive = true` when beaming passwords.
5. **Enable R8 / ProGuard:** Configure code shrinking and obfuscation in [`android/app/build.gradle.kts`](file:///media/data106/Projects/EchoFiles_Linux/android/app/build.gradle.kts#L108).

### Priority 3: Low Severity (Hygiene & Defense-in-Depth)
1. Handle errors in `getrandom::fill` during SFTP password generation in [`crates/connect/src/sftp.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/connect/src/sftp.rs#L42).
2. Disallow `timestamp == 0` fallback in [`crates/phone/src/identity.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/phone/src/identity.rs#L152).
3. Provide a toggle to silence cleartext LAN UDP discovery announcements on public/untrusted networks.
4. Zeroize passwords in memory within [`crates/disks/src/polkit.rs`](file:///media/data106/Projects/EchoFiles_Linux/crates/disks/src/polkit.rs#L134).