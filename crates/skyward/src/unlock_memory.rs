//! Remembering the owner credential is decided by the real unlock result, not
//! by submitting it. One Lifecycle lasts for the entire recovery process.
//! Its Store Adapter protects plaintext with private filesystem permissions.

use crate::credentials;
use anyhow::Result;
use skyward_ui::app::{Keys, Secret};

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const OWNER_BLOCKED: [&str; 3] = [
    "主用户的存储仍未打开；请重试打开 data 分区",
    "主使用者的儲存仍未開啟；請重試開啟 data 分割區",
    "Owner storage is still closed. Try opening the data partition again.",
];
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const CACHE_UNREAD: [&str; 3] = [
    "读取记住的解密凭据遇到问题；请手动输入",
    "讀取記住的解密憑據遇到問題；請手動輸入",
    "Reading the remembered credential failed. Enter it manually.",
];
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const CACHE_UNCHANGED: [&str; 3] = [
    "保存或清除解密凭据遇到问题；请手动解密",
    "儲存或清除解密憑據遇到問題；請手動解密",
    "Updating the remembered credential failed. Unlock manually.",
];
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const AUTOMATIC_FAILED: [&str; 3] = [
    "记住的凭据未打开用户存储；请手动输入",
    "記住的憑據未開啟使用者儲存；請手動輸入",
    "The remembered credential did not open the user's files. Enter it manually.",
];
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const UNLOCK_RETRY: [&str; 3] = [
    "用户存储仍未打开；请重新输入解密凭据",
    "使用者儲存仍未開啟；請重新輸入解密憑據",
    "The user's files are still closed. Enter the credential again.",
];
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const UNLOCK_NOT_STARTED: [&str; 3] = [
    "解密任务尚未启动；请手动重试",
    "解密工作尚未啟動；請手動重試",
    "The unlock job did not start. Try again manually.",
];

/// Only owner credentials cross this Seam; neither Adapter validates a lock.
pub(crate) trait CredentialStore {
    fn read(&self) -> Result<Option<Secret>>;
    fn write(&self, code: &Secret) -> Result<()>;
    fn forget(&self) -> Result<()>;
}

impl CredentialStore for credentials::Store {
    fn read(&self) -> Result<Option<Secret>> {
        credentials::Store::read(self)
            .map(|stored| stored.map(|code| Secret(code.expose().to_owned())))
    }

    fn write(&self, code: &Secret) -> Result<()> {
        credentials::Store::write(self, &code.0)
    }

    fn forget(&self) -> Result<()> {
        credentials::Store::forget(self)
    }
}

#[cfg(target_os = "android")]
pub(crate) struct PrivateStore;

#[cfg(target_os = "android")]
impl CredentialStore for PrivateStore {
    fn read(&self) -> Result<Option<Secret>> {
        credentials::read().map(|stored| stored.map(|code| Secret(code.expose().to_owned())))
    }

    fn write(&self, code: &Secret) -> Result<()> {
        credentials::write(&code.0)
    }

    fn forget(&self) -> Result<()> {
        credentials::forget()
    }
}

/// Projection of a Decryptor's Closed result, not an inferred unlock outcome.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClosedUser {
    pub user: u32,
    pub made_up: bool,
    pub keys: Keys,
}

impl ClosedUser {
    /// Runtime Adapter: these fields come from the actual Closed record.
    #[cfg(target_os = "android")]
    pub(crate) fn from_closed(closed: &skyward_crypto::data::Closed) -> Self {
        use skyward_crypto::user::Lock;
        let keys = match closed.lock {
            Lock::PATTERN => Keys::Pattern,
            Lock::PIN => Keys::Digits,
            _ => Keys::Letters,
        };
        Self { user: closed.user, made_up: closed.made_up, keys }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Waiting {
    Open,
    User { user: u32, keys: Keys },
    OwnerBlocked,
}

pub(crate) fn waiting(closed: impl IntoIterator<Item = ClosedUser>) -> Waiting {
    let mut other = None;
    for user in closed {
        if user.user == 0 {
            return if user.made_up {
                Waiting::OwnerBlocked
            } else {
                Waiting::User { user: 0, keys: user.keys }
            };
        }
        if !user.made_up && other.is_none() {
            other = Some(user);
        }
    }
    other.map_or(Waiting::Open, |user| Waiting::User { user: user.user, keys: user.keys })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Completion {
    Unchanged,
    Saved,
    AutomaticAccepted,
    AutomaticFailed,
}

#[derive(Debug)]
enum Attempt {
    Manual(Secret),
    Automatic,
}

#[derive(Default, Debug)]
pub(crate) struct Lifecycle {
    automatic_used: bool,
    pending: Option<Attempt>,
}

impl Lifecycle {
    /// Only a successful ordinary Opened result may call this. Missing/bad
    /// storage stays manual; this process never tries a remembered code twice.
    pub(crate) fn root_opened(
        &mut self,
        remember: bool,
        closed: impl IntoIterator<Item = ClosedUser>,
        store: &impl CredentialStore,
    ) -> Result<Option<Secret>> {
        if !remember || self.automatic_used || self.pending.is_some()
            || !matches!(waiting(closed), Waiting::User { user: 0, .. })
        {
            return Ok(None);
        }
        self.automatic_used = true;
        let code = store.read()?;
        if code.is_some() {
            self.pending = Some(Attempt::Automatic);
        }
        Ok(code)
    }

    /// Called by the single runtime Unlock branch before it starts the worker.
    /// A submission is only a candidate, and an automatic mark is preserved.
    pub(crate) fn submitted(&mut self, remember: bool, user: u32, code: &Secret) {
        if matches!(self.pending, Some(Attempt::Automatic)) {
            return;
        }
        self.pending = (remember && user == 0).then(|| Attempt::Manual(code.clone()));
    }

    /// Adapter projects only IDs from an actual Unlocked(Ok(still)) result;
    /// Err stays Err, and absence of a result never reaches this method.
    pub(crate) fn unlocked(
        &mut self,
        remember: bool,
        result: Result<impl IntoIterator<Item = u32>, ()>,
        store: &impl CredentialStore,
    ) -> Result<Completion> {
        let owner_open = result.is_ok_and(|still| !still.into_iter().any(|user| user == 0));
        match self.pending.take() {
            Some(Attempt::Manual(code)) if remember && owner_open => {
                store.write(&code)?;
                Ok(Completion::Saved)
            }
            Some(Attempt::Automatic) if owner_open => Ok(Completion::AutomaticAccepted),
            Some(Attempt::Automatic) => {
                store.forget()?;
                Ok(Completion::AutomaticFailed)
            }
            _ => Ok(Completion::Unchanged),
        }
    }

    /// The result Adapter preserves Err and projects actual Closed records.
    /// It never treats missing results or the absence of a manual lock as success.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn unlocked_result<T>(
        &mut self,
        remember: bool,
        result: &Result<Vec<T>, String>,
        user: impl Fn(&T) -> u32,
        store: &impl CredentialStore,
    ) -> Result<Completion> {
        self.unlocked(remember, result.as_ref().map(|still| still.iter().map(user)).map_err(|_| ()), store)
    }

    /// An attempt without a started worker has no unlock result to save.
    pub(crate) fn not_started(&mut self, store: &impl CredentialStore) -> Result<()> {
        if matches!(self.pending.take(), Some(Attempt::Automatic)) {
            store.forget()?;
        }
        Ok(())
    }

    /// Clear a pending candidate before the filesystem operation, including
    /// when deletion fails. Enabling remember later never resurrects it.
    pub(crate) fn forget(&mut self, store: &impl CredentialStore) -> Result<()> {
        self.pending = None;
        store.forget()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_successful_owner_result_can_save_a_manual_candidate() {
        let temporary = tempfile::tempdir().unwrap();
        let store = credentials::Store::at(&temporary.path().join("owner"));
        let mut memory = Lifecycle::default();
        memory.submitted(true, 0, &Secret("owner-code-fixture".into()));
        assert!(credentials::Store::read(&store).unwrap().is_none(), "submitting is not success");
        assert_eq!(memory.unlocked(true, Ok([10, 11]), &store).unwrap(), Completion::Saved);
        assert_eq!(credentials::Store::read(&store).unwrap().unwrap().expose(), "owner-code-fixture");
        assert_eq!(memory.unlocked(true, Ok([]), &store).unwrap(), Completion::Unchanged,
            "a repeated result has no candidate to save again");
    }

    #[test]
    fn wrong_codes_other_users_and_owner_still_closed_do_not_replace_the_store() {
        let temporary = tempfile::tempdir().unwrap();
        let store = credentials::Store::at(&temporary.path().join("owner"));
        credentials::Store::write(&store, "previous-owner-fixture").unwrap();
        let mut memory = Lifecycle::default();
        memory.submitted(true, 0, &Secret("wrong-code-fixture".into()));
        assert_eq!(memory.unlocked(true, Err::<[u32; 0], ()>(()), &store).unwrap(), Completion::Unchanged);
        memory.submitted(true, 10, &Secret("other-user-fixture".into()));
        assert_eq!(memory.unlocked(true, Ok([11]), &store).unwrap(), Completion::Unchanged);
        memory.submitted(true, 0, &Secret("owner-stays-closed-fixture".into()));
        assert_eq!(memory.unlocked(true, Ok([10, 0]), &store).unwrap(), Completion::Unchanged);
        memory.submitted(false, 0, &Secret("remember-off-fixture".into()));
        assert_eq!(memory.unlocked(true, Ok([]), &store).unwrap(), Completion::Unchanged);
        memory.submitted(true, 0, &Secret("disabled-at-result-fixture".into()));
        assert_eq!(memory.unlocked(false, Ok([]), &store).unwrap(), Completion::Unchanged);
        assert_eq!(credentials::Store::read(&store).unwrap().unwrap().expose(), "previous-owner-fixture");
    }

    #[test]
    fn disabling_remember_forgets_an_inflight_candidate_even_after_reenabled() {
        let temporary = tempfile::tempdir().unwrap();
        let store = credentials::Store::at(&temporary.path().join("owner"));
        credentials::Store::write(&store, "previous-owner-fixture").unwrap();
        let mut memory = Lifecycle::default();
        memory.submitted(true, 0, &Secret("inflight-owner-fixture".into()));
        memory.forget(&store).unwrap();
        assert!(credentials::Store::read(&store).unwrap().is_none());
        assert_eq!(memory.unlocked(true, Ok([]), &store).unwrap(), Completion::Unchanged);
        assert!(credentials::Store::read(&store).unwrap().is_none(), "re-enabling never backfills the old attempt");
    }

    #[test]
    fn a_remembered_owner_code_is_offered_once_and_an_automatic_success_is_not_resaved() {
        let temporary = tempfile::tempdir().unwrap();
        let store = credentials::Store::at(&temporary.path().join("owner"));
        credentials::Store::write(&store, "remembered-owner-fixture").unwrap();
        let owner = ClosedUser { user: 0, made_up: false, keys: Keys::Digits };
        let mut memory = Lifecycle::default();
        assert!(memory.root_opened(false, [owner], &store).unwrap().is_none(), "default Off stays manual");
        assert!(memory.root_opened(true, [], &store).unwrap().is_none(), "no closed owner needs no credential");
        assert!(memory.root_opened(true, [ClosedUser { user: 10, ..owner }], &store).unwrap().is_none(),
            "a stored owner code is never sent to another user");
        assert!(memory.root_opened(true, [ClosedUser { made_up: true, ..owner }], &store).unwrap().is_none(),
            "a made-up owner lock is never answered with a user's remembered code");
        let code = memory.root_opened(true, [owner], &store).unwrap().expect("a real owner can use the remembered code");
        assert_eq!(code.0, "remembered-owner-fixture");
        let debug = format!("{memory:?} {code:?}");
        assert!(!debug.contains("remembered-owner-fixture"));
        memory.submitted(true, 0, &code);
        assert_eq!(memory.unlocked(true, Ok([10]), &store).unwrap(), Completion::AutomaticAccepted,
            "the shared Unlock branch preserves the Automatic mark");
        assert!(memory.root_opened(true, [owner], &store).unwrap().is_none(), "reopening never retries in this process");
        assert_eq!(credentials::Store::read(&store).unwrap().unwrap().expose(), "remembered-owner-fixture");
    }

    #[test]
    fn automatic_error_or_owner_still_closed_forgets_and_returns_to_manual() {
        for owner_still_closed in [false, true] {
            let temporary = tempfile::tempdir().unwrap();
            let store = credentials::Store::at(&temporary.path().join("owner"));
            credentials::Store::write(&store, "stale-owner-fixture").unwrap();
            let owner = ClosedUser { user: 0, made_up: false, keys: Keys::Digits };
            let mut memory = Lifecycle::default();
            let code = memory.root_opened(true, [owner], &store).unwrap().unwrap();
            memory.submitted(true, 0, &code);
            let result = if owner_still_closed { Ok(vec![10, 0]) } else { Err(()) };
            assert_eq!(memory.unlocked(true, result, &store).unwrap(), Completion::AutomaticFailed);
            assert!(credentials::Store::read(&store).unwrap().is_none(), "the invalid remembered credential is deleted");
            credentials::Store::write(&store, "replacement-owner-fixture").unwrap();
            assert!(memory.root_opened(true, [owner], &store).unwrap().is_none(), "neither a new cache nor re-opening permits a second automatic try");
            memory.submitted(true, 0, &Secret("correct-manual-fixture".into()));
            assert_eq!(memory.unlocked(true, Ok([]), &store).unwrap(), Completion::Saved,
                "manual unlock stays available after an automatic failure");
            assert_eq!(credentials::Store::read(&store).unwrap().unwrap().expose(), "correct-manual-fixture");
        }
    }

    #[test]
    fn owner_is_selected_first_and_a_made_up_closed_owner_is_never_shown_as_open() {
        let owner = ClosedUser { user: 0, made_up: false, keys: Keys::Digits };
        let other = ClosedUser { user: 10, made_up: false, keys: Keys::Pattern };
        assert_eq!(waiting([other, owner]), Waiting::User { user: 0, keys: Keys::Digits });
        let blocked = ClosedUser { made_up: true, ..owner };
        assert_eq!(waiting([blocked]), Waiting::OwnerBlocked,
            "absence of a user-supplied lock is not evidence that owner storage opened");
        assert_eq!(waiting([other, blocked]), Waiting::OwnerBlocked,
            "another user's control must not hide the still-closed owner");
        assert_eq!(waiting([other]), Waiting::User { user: 10, keys: Keys::Pattern });
        assert_eq!(waiting([ClosedUser { made_up: true, ..other }]), Waiting::Open,
            "only the closed owner blocks owner storage once no user-set locks remain");
        assert_eq!(waiting([]), Waiting::Open);
    }

    #[test]
    fn missing_or_corrupt_store_stays_manual_and_does_not_retry_this_process() {
        for corrupt in [false, true] {
            let temporary = tempfile::tempdir().unwrap();
            let directory = temporary.path().join("owner");
            let store = credentials::Store::at(&directory);
            if corrupt {
                credentials::Store::write(&store, "cache-before-corruption-fixture").unwrap();
                std::fs::write(directory.join("user0.v1"), b"malformed-cache-fixture").unwrap();
            }
            let mut memory = Lifecycle::default();
            let owner = ClosedUser { user: 0, made_up: false, keys: Keys::Digits };
            let offered = memory.root_opened(true, [owner], &store);
            if corrupt {
                assert!(offered.is_err(), "a damaged real Store is reported for manual fallback");
            } else {
                assert!(offered.unwrap().is_none());
            }
            assert_eq!(memory.unlocked(true, Ok([]), &store).unwrap(), Completion::Unchanged,
                "a missing remembered code never invents a successful candidate");
            credentials::Store::write(&store, "new-cache-fixture").unwrap();
            assert!(memory.root_opened(true, [owner], &store).unwrap().is_none(),
                "there is at most one ordinary opening read in a recovery process");
            memory.submitted(true, 0, &Secret("manual-after-cache-miss-fixture".into()));
            assert_eq!(memory.unlocked(true, Ok([]), &store).unwrap(), Completion::Saved);
            assert_eq!(credentials::Store::read(&store).unwrap().unwrap().expose(), "manual-after-cache-miss-fixture");
        }
    }

    #[test]
    fn a_store_error_during_forget_does_not_resurrect_the_inflight_candidate() {
        use std::os::unix::fs::PermissionsExt;
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("owner");
        let store = credentials::Store::at(&directory);
        credentials::Store::write(&store, "previous-owner-fixture").unwrap();
        let mut memory = Lifecycle::default();
        memory.submitted(true, 0, &Secret("old-inflight-fixture".into()));
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(memory.forget(&store).is_err());
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(memory.unlocked(true, Ok([]), &store).unwrap(), Completion::Unchanged);
        assert_eq!(credentials::Store::read(&store).unwrap().unwrap().expose(), "previous-owner-fixture",
            "the earlier candidate never replaces the intact old file after deletion error");
    }

    #[test]
    fn an_attempt_without_a_started_worker_never_leaves_a_candidate_to_save() {
        let temporary = tempfile::tempdir().unwrap();
        let store = credentials::Store::at(&temporary.path().join("owner"));
        credentials::Store::write(&store, "previous-owner-fixture").unwrap();
        let mut memory = Lifecycle::default();
        memory.submitted(true, 0, &Secret("thread-not-started-fixture".into()));
        memory.not_started(&store).unwrap();
        assert_eq!(memory.unlocked(true, Ok([]), &store).unwrap(), Completion::Unchanged,
            "a later unrelated result never completes a failed-to-start submission");
        assert_eq!(credentials::Store::read(&store).unwrap().unwrap().expose(), "previous-owner-fixture",
            "a manual thread start error does not invalidate the older remembered credential");
        let owner = ClosedUser { user: 0, made_up: false, keys: Keys::Digits };
        let code = memory.root_opened(true, [owner], &store).unwrap().unwrap();
        memory.submitted(true, 0, &code);
        memory.not_started(&store).unwrap();
        assert!(credentials::Store::read(&store).unwrap().is_none(),
            "an automatic attempt that never starts returns to manual and forgets the stale cache");
        assert!(memory.root_opened(true, [owner], &store).unwrap().is_none(), "the process one-shot stays consumed");
        memory.submitted(true, 0, &Secret("new-manual-fixture".into()));
        assert_eq!(memory.unlocked(true, Ok([]), &store).unwrap(), Completion::Saved);
    }
}
