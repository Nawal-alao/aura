//! Tiny locale selection for user-facing strings.
//!
//! Aura is English-first. This module only exists so the handful of trust-
//! critical messages (session, decryption, doctor hints) can follow the system
//! language when it is known, instead of forcing English on a non-English
//! Omarchy install. Unknown locales fall back to English.
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En,
    Fr,
}

impl Lang {
    pub fn from_tag(tag: &str) -> Self {
        let lower = tag.trim().to_ascii_lowercase();
        let base = lower
            .split(['.', '@'])
            .next()
            .unwrap_or(&lower)
            .split(['_', '-'])
            .next()
            .unwrap_or(&lower);
        match base {
            "fr" => Self::Fr,
            _ => Self::En,
        }
    }
}

/// The system language, read once.
///
/// Respects the usual POSIX precedence: `LC_ALL`, then `LC_MESSAGES`, then
/// `LANG`. `C`/`POSIX`/empty mean "unspecified" and fall back to English.
pub fn system_lang() -> Lang {
    static LANG: OnceLock<Lang> = OnceLock::new();
    *LANG.get_or_init(|| {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                let value = value.to_string_lossy();
                let v = value.trim();
                if v.is_empty() || v == "C" || v == "POSIX" {
                    continue;
                }
                return Lang::from_tag(v);
            }
        }
        Lang::En
    })
}

#[derive(Debug, Clone, Copy)]
pub enum Msg {
    SessionExpired,
    CannotDecryptMissingKey,
    OpenedRoom,
    CouldNotCreate,
    CouldNotLeave,
    Joined,
    JoinFailed,
    LoggedOut,
    LoggedIn,
    NoSession,
    SessionReadableByOthers,
    DoctorFixPermissions,
    DoctorNoSession,
    DoctorSessionUnreadable,
    DoctorNoStatus,
    DoctorStatusUnparseable,
    DoctorPhaseError,
    DoctorDaemonRunning,
    DoctorNoSocket,
    PressLToLogin,
    UsageLeave,
    UsageForget,
    UsageIdentityReset,
    ConfirmLeave,
    ConfirmForget,
    ConfirmResetIdentity,
    ConfirmYesHint,
}

pub fn t(msg: Msg) -> &'static str {
    match (system_lang(), msg) {
        (Lang::Fr, Msg::SessionExpired) => "session expirée : appuie sur L dans la TUI pour te reconnecter, ou lance `aura login`",
        (_, Msg::SessionExpired) => "session expired: press L in the TUI to log in again, or run `aura login`",
        (Lang::Fr, Msg::CannotDecryptMissingKey) => "message impossible à déchiffrer (clé manquante). Vérifie cet appareil ou récupère les clés (:recovery).",
        (_, Msg::CannotDecryptMissingKey) => "message could not be decrypted (missing key). Verify this device or recover keys (:recovery).",
        (Lang::Fr, Msg::OpenedRoom) => "salon ouvert",
        (_, Msg::OpenedRoom) => "opened room",
        (Lang::Fr, Msg::CouldNotCreate) => "impossible de créer",
        (_, Msg::CouldNotCreate) => "could not create",
        (Lang::Fr, Msg::CouldNotLeave) => "impossible de quitter",
        (_, Msg::CouldNotLeave) => "could not leave",
        (Lang::Fr, Msg::Joined) => "rejoint",
        (_, Msg::Joined) => "joined",
        (Lang::Fr, Msg::JoinFailed) => "impossible de rejoindre",
        (_, Msg::JoinFailed) => "could not join",
        (Lang::Fr, Msg::LoggedOut) => "déconnecté",
        (_, Msg::LoggedOut) => "logged out",
        (Lang::Fr, Msg::LoggedIn) => "connecté ; session enregistrée dans",
        (_, Msg::LoggedIn) => "logged in; session saved to",
        (Lang::Fr, Msg::NoSession) => "aucune session à supprimer",
        (_, Msg::NoSession) => "no session to remove",
        (Lang::Fr, Msg::SessionReadableByOthers) => "la session est lisible par d'autres utilisateurs",
        (_, Msg::SessionReadableByOthers) => "session is readable by others",
        (Lang::Fr, Msg::DoctorFixPermissions) => "corriger avec :",
        (_, Msg::DoctorFixPermissions) => "fix with:",
        (Lang::Fr, Msg::DoctorNoSession) => "pas encore de session ; lance `aura` pour l'écran de connexion",
        (_, Msg::DoctorNoSession) => "no session yet; run `aura` for the login screen",
        (Lang::Fr, Msg::DoctorSessionUnreadable) => "fichier de session illisible ou corrompu ; reconnecte-toi",
        (_, Msg::DoctorSessionUnreadable) => "session file is unreadable or corrupt; log in again",
        (Lang::Fr, Msg::DoctorNoStatus) => "pas de status.json ; le daemon n'a probablement pas tourné",
        (_, Msg::DoctorNoStatus) => "no status.json; the daemon has probably not run",
        (Lang::Fr, Msg::DoctorStatusUnparseable) => "status.json ne se lit pas",
        (_, Msg::DoctorStatusUnparseable) => "status.json does not parse",
        (Lang::Fr, Msg::DoctorPhaseError) => "erreur de phase",
        (_, Msg::DoctorPhaseError) => "phase error",
        (Lang::Fr, Msg::DoctorDaemonRunning) => "daemon en cours d'exécution (socket présent)",
        (_, Msg::DoctorDaemonRunning) => "daemon running (socket present)",
        (Lang::Fr, Msg::DoctorNoSocket) => "aucun socket daemon ; lance `aura` ou `aura-daemon`",
        (_, Msg::DoctorNoSocket) => "no daemon socket; run `aura` (or start aura-daemon)",
        (Lang::Fr, Msg::PressLToLogin) => "appuie sur L pour te connecter",
        (_, Msg::PressLToLogin) => "press L to log in",
        (Lang::Fr, Msg::UsageLeave) => "utilisation : :leave",
        (_, Msg::UsageLeave) => "usage: :leave",
        (Lang::Fr, Msg::UsageForget) => "utilisation : :forget",
        (_, Msg::UsageForget) => "usage: :forget",
        (Lang::Fr, Msg::UsageIdentityReset) => "utilisation : :identity reset <motdepasse>",
        (_, Msg::UsageIdentityReset) => "usage: :identity reset <password>",
        (Lang::Fr, Msg::ConfirmLeave) => "quitter ? tape :yes pour confirmer (une autre commande annule)",
        (_, Msg::ConfirmLeave) => "leave? type :yes to confirm (any other command cancels)",
        (Lang::Fr, Msg::ConfirmForget) => "oublier ? tape :yes pour quitter et effacer ce salon",
        (_, Msg::ConfirmForget) => "forget? type :yes to leave and erase it",
        (Lang::Fr, Msg::ConfirmResetIdentity) => "réinitialiser l'identité ? les autres sessions seront dévérifiées. tape :yes pour confirmer",
        (_, Msg::ConfirmResetIdentity) => "reset identity? other sessions will be unverified. type :yes to confirm",
        (Lang::Fr, Msg::ConfirmYesHint) => "tape :yes pour confirmer",
        (_, Msg::ConfirmYesHint) => "type :yes to confirm",
    }
}
