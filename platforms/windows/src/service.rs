//! The text input processor: sinks for keys and focus, lazy per-thread session.
//! TSF loads this DLL into every application, so everything heavy (models, files) waits for
//! the first key typed, and nothing may panic across the COM boundary.

use std::cell::{Cell, RefCell, RefMut};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use tacit_core::session::NoopClient;
use tacit_core::store::keys::{ChordKey, HangulAction, KeyAction, Mods};
use tacit_core::store::policy::{AppPolicy, Override};
use tacit_core::{
    make_engine, AppPolicies, InputSession, Key, Languages, LearningEngine, Settings,
};
use windows::core::{implement, Error, IUnknownImpl, Interface, Ref, Result, BOOL, GUID};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::TextServices::*;

use crate::candidates::CandidateWindow;
use crate::client::{EditSession, TsfClient};
use crate::display;
use crate::ghost::Ghost;
use crate::guids::{CLSID_TACIT, GUID_DISPLAY_ATTRIBUTE, PROFILES};
use crate::keymap::{chord_key, held_mods, key_for, send_shortcut, sent_by_us};
#[cfg(feature = "japanese")]
use crate::shared::converter;
use crate::shared::{engine, history, refresh_packs, reload_engines};

/// Whether the active keyboard profile is the one with Tab completion (None: it isn't ours, or
/// TSF won't say).
fn active_profile_has_completion() -> Option<bool> {
    // SAFETY: COM objects created and used on this thread; the struct is plain data.
    unsafe {
        let profiles: ITfInputProcessorProfileMgr =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut profile: TF_INPUTPROCESSORPROFILE = std::mem::zeroed();
        profiles
            .GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut profile)
            .ok()?;
        if profile.clsid != CLSID_TACIT {
            return None;
        }
        PROFILES
            .iter()
            .find(|(guid, _, _)| *guid == profile.guidProfile)
            .map(|(_, _, completion)| *completion)
    }
}

fn guard<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(Error::from(E_FAIL)))
}

fn guard_bool(f: impl FnOnce() -> bool) -> BOOL {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(false).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamps {
    settings: Option<SystemTime>,
    apps: Option<SystemTime>,
    lexicon: Option<SystemTime>,
}

impl Stamps {
    fn read() -> Self {
        let modified = |p: Option<PathBuf>| {
            p.and_then(|p| std::fs::metadata(p).ok())
                .and_then(|m| m.modified().ok())
        };
        Self {
            settings: modified(Settings::store_path()),
            apps: modified(AppPolicies::store_path()),
            lexicon: modified(LearningEngine::default_store_path()),
        }
    }
}

/// State shared by the text service and its helper COM objects.
pub struct Inner {
    thread_mgr: RefCell<Option<ITfThreadMgr>>,
    pub client_id: Cell<u32>,
    session: RefCell<Option<InputSession>>,
    settings: RefCell<Settings>,
    /// The composition being typed into, while there is one.
    pub composition: RefCell<Option<ITfComposition>>,
    pub comp_sink: RefCell<Option<ITfCompositionSink>>,
    /// Atom of the display attribute (0: not registered).
    pub da_atom: Cell<u32>,
    /// The Tab-completion hint under the word being typed.
    pub ghost: Ghost,
    /// The candidate list under the word being converted.
    pub candidates: CandidateWindow,
    /// The active profile is the one with Tab completion (the picker offers both).
    completion_profile: Cell<bool>,
    /// The document manager that last got focus (a raw pointer, only ever compared).
    last_focus: Cell<usize>,
    cookie: Cell<u32>,
    /// A key handled in OnTestKeyDown (OnKeyDown then only confirms it).
    eaten_in_test: Cell<Option<u32>>,
    /// A modifier that went down alone and has not been joined by another key (it is an
    /// assigned key when released).
    pending_modifier: Cell<Option<ChordKey>>,
    exe: String,
    policy: Cell<AppPolicy>,
    stamps: Cell<Stamps>,
}

impl Inner {
    fn new() -> Self {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        Self {
            thread_mgr: RefCell::new(None),
            client_id: Cell::new(0),
            session: RefCell::new(None),
            settings: RefCell::new(Settings::load(Settings::store_path().as_deref())),
            composition: RefCell::new(None),
            comp_sink: RefCell::new(None),
            da_atom: Cell::new(0),
            ghost: Ghost::default(),
            candidates: CandidateWindow::default(),
            completion_profile: Cell::new(true),
            last_focus: Cell::new(0),
            cookie: Cell::new(0),
            eaten_in_test: Cell::new(None),
            pending_modifier: Cell::new(None),
            exe,
            policy: Cell::new(AppPolicy::STANDARD),
            stamps: Cell::new(Stamps::read()),
        }
    }

    /// The typing session, built on first use (an app that never types never pays for it).
    pub fn session(&self) -> RefMut<'_, InputSession> {
        let mut slot = self.session.borrow_mut();
        if slot.is_none() {
            let settings = self.settings.borrow();
            refresh_packs(&settings.languages);
            let mut policies = AppPolicies::load(AppPolicies::store_path().as_deref());
            // Languages whose packs aren't installed are left out. With none left, every key
            // goes to the app as typed, and the engine behind this session is a throwaway one:
            // the shared engines are only ever built over real models, so a pack installed
            // later is picked up on the next rebuild.
            let (_languages, engine) = match settings.languages.available() {
                Some(languages) => {
                    if languages != settings.languages {
                        self.trace("language packs missing: some languages are left out");
                    }
                    let engine = engine(&languages);
                    (languages, engine)
                }
                None => {
                    self.trace("language packs missing: keys go through as typed");
                    policies = AppPolicies::new([(
                        AppPolicies::DEFAULT_KEY.to_string(),
                        Override {
                            enabled: Some(false),
                            ..Override::default()
                        },
                    )]);
                    let languages = Languages::legacy(false);
                    let engine = make_engine(None, &languages);
                    (languages, engine)
                }
            };
            let mut session = InputSession::new(engine, policies, settings.return_confirms_only);
            #[cfg(feature = "japanese")]
            #[cfg(feature = "japanese")]
            if _languages.contains(tacit_core::Language::Japanese)
                && tacit_core::pack::available(tacit_core::Language::Japanese)
            {
                session = session.with_japanese(converter(), settings.live_conversion);
            }
            #[cfg(feature = "japanese")]
            #[cfg(feature = "japanese")]
            session.set_full_width_digits(settings.full_width_digits);
            #[cfg(feature = "japanese")]
            #[cfg(feature = "japanese")]
            session.set_full_width_space(settings.full_width_space);
            if settings.autocomplete && self.completion_profile.get() {
                session = session.with_history(history());
            }
            session.activate(Some(&self.exe));
            *slot = Some(session);
        }
        RefMut::map(slot, |s| s.as_mut().expect("just built"))
    }

    /// Reads which of our profiles the user picked. Returns whether it changed (the session is
    /// then rebuilt with or without completion).
    fn refresh_profile(&self) -> bool {
        let Some(with_completion) = active_profile_has_completion() else {
            return false;
        };
        self.completion_profile.replace(with_completion) != with_completion
    }

    /// Appends an event to %APPDATA%\tacit\debug.log, only while a file named debug.on sits
    /// next to it. Event names only: never what was typed, nor which keys.
    pub fn trace(&self, what: &str) {
        use std::io::Write;
        let Some(dir) = tacit_core::support_dir() else {
            return;
        };
        if !dir.join("debug.on").exists() {
            return;
        }
        let ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("debug.log"))
        {
            let _ = writeln!(file, "{ms} {} {what}", self.exe);
        }
    }

    /// The assigned action of this key event, for keys other than lone modifiers (those act
    /// when released, see `key_up`).
    fn key_action(&self, vk: u32, lparam: isize) -> Option<KeyAction> {
        let key = chord_key(vk, lparam).filter(|k| !k.is_modifier())?;
        self.settings.borrow().key_action(held_mods(), key)
    }

    /// Notes whether a modifier went down alone (it acts on release if nothing joins it).
    fn note_key_down(&self, vk: u32, lparam: isize) {
        // Only the other modifiers count: whether this key already shows as held depends on
        // when the system updated the key state.
        let alone = chord_key(vk, lparam).filter(|&k| {
            let mut others = held_mods();
            match k {
                ChordKey::Ctrl | ChordKey::RCtrl => others.ctrl = false,
                ChordKey::Alt | ChordKey::RAlt => others.alt = false,
                _ => others.shift = false,
            }
            k.is_modifier() && others.count() == 0
        });
        if alone.is_some() && self.pending_modifier.get().is_none() {
            self.trace("modifier down alone");
        }
        self.pending_modifier.set(alone);
    }

    /// Whether the key is ours to look at (TSF asks before it delivers).
    fn wants(&self, vk: u32, lparam: isize) -> bool {
        let cached = self.policy.get();
        if !cached.enabled || cached.use_system_ime {
            return false;
        }
        let action = self.key_action(vk, lparam);
        let session = self.session();
        let policy = session.policy();
        if let Some(action) = action {
            if !allows_key_action(action, policy, session.paused()) {
                return false;
            }
            return match action {
                KeyAction::Pause | KeyAction::Send => true,
                KeyAction::Flip => session.is_composing() || session.has_flip_window(),
            };
        }
        if !policy.enabled || policy.use_system_ime || session.paused() {
            return false;
        }
        let Some(key) = key_for(vk) else { return false };
        matches!(key, Key::Letter(_))
            || session.is_composing()
            || session.is_converting()
            || session.has_flip_window()
            || session.claims_key(key)
    }

    /// TSF asks whether we take the key. Letters: yes, typed in `key_down`. A key that may end
    /// the word and then belong to the app (Space, punctuation, Enter, Tab, arrows) is handled
    /// right here, because an app that talks IMM32 (KakaoTalk, any RichEdit) never gets back a
    /// key we said we'd take: the answer has to be final now.
    fn test_key_down(self: &Rc<Self>, context: &ITfContext, vk: u32, lparam: isize) -> bool {
        if sent_by_us() {
            return false; // a shortcut we pressed: the app's
        }
        self.note_key_down(vk, lparam);
        self.eaten_in_test.set(None);
        if !self.wants(vk, lparam) {
            return false;
        }
        if matches!(
            self.key_action(vk, lparam),
            Some(KeyAction::Pause | KeyAction::Send)
        ) || matches!(key_for(vk), Some(Key::Letter(_)))
        {
            return true;
        }
        let eaten = self.key_down(context, vk, lparam);
        self.eaten_in_test.set(eaten.then_some(vk));
        eaten
    }

    fn key_down(self: &Rc<Self>, context: &ITfContext, vk: u32, lparam: isize) -> bool {
        if sent_by_us() {
            return false; // a shortcut we pressed: the app's
        }
        self.note_key_down(vk, lparam);
        let action = self.key_action(vk, lparam);
        let pause = action == Some(KeyAction::Pause);
        if !self.wants(vk, lparam) {
            return false;
        }
        if action == Some(KeyAction::Send) {
            if (lparam >> 30) & 1 == 0 {
                self.send_hangul_shortcut();
            }
            return true; // the Han/Eng key itself is replaced by the shortcut
        }
        if pause && (lparam >> 30) & 1 == 1 {
            return true; // auto-repeat of the pause key
        }
        let key = match action {
            Some(KeyAction::Pause | KeyAction::Send) => None,
            // Esc keeps its own behavior; every other switch key always switches.
            Some(KeyAction::Flip) => Some(match key_for(vk) {
                Some(Key::Escape) => Key::Escape,
                _ => Key::Cycle,
            }),
            // An Esc that is not assigned goes to the app like any other key.
            None => key_for(vk).map(|k| if k == Key::Escape { Key::Other } else { k }),
        };
        let by_assignment = action == Some(KeyAction::Flip);
        if let Some(action) = action {
            self.trace(&format!("key action: {action:?}"));
        }
        let resend = Rc::new(Cell::new(false));
        let (flag, transitory) = (resend.clone(), is_transitory(context));
        let eaten = run_edit(self, context, move |inner, client| {
            if client.is_password() {
                // A password field: nothing typed there is looked at, counted or learned.
                return false;
            }
            let mut session = inner.session();
            let handled = match key {
                Some(key) => {
                    let composing = session.is_composing();
                    let handled = session.handle(key, client);
                    // A key that confirms the word and also goes to the app (Space, punctuation,
                    // Return with returnConfirmsOnly off): an IMM32 app gets the confirmed word
                    // as messages posted behind that key, so a plain edit (File Explorer's
                    // rename box) puts the space or dot before the word, and KakaoTalk sends the
                    // message before the word lands. Take the key and send a fresh one, which
                    // reaches the app after the confirmed word.
                    let again = transitory && composing && !handled && !by_assignment;
                    flag.set(again);
                    handled || again
                }
                None => {
                    session.toggle_pause(client);
                    true
                }
            };
            client.show_hint(session.suggestion().as_deref());
            client.show_candidates(session.candidate_page().as_ref());
            handled
        });
        if resend.get() {
            press(vk);
        }
        eaten
    }

    /// A modifier released with nothing pressed in between is itself an assigned key.
    fn key_up(self: &Rc<Self>, context: &ITfContext, vk: u32, lparam: isize) -> bool {
        let Some(key) = chord_key(vk, lparam).filter(|k| k.is_modifier()) else {
            return false;
        };
        if self.pending_modifier.take() != Some(key) {
            return false;
        }
        let cached = self.policy.get();
        if !cached.enabled || cached.use_system_ime {
            return false;
        }
        let action = self.settings.borrow().key_action(Mods::NONE, key);
        self.trace(&format!("modifier up alone: {action:?}"));
        action.is_some_and(|action| {
            let allowed = {
                let session = self.session();
                allows_key_action(action, session.policy(), session.paused())
            };
            allowed && self.act_on(context, action)
        })
    }

    /// The right Alt went down or up on this thread (`hook`). True: it is an assigned key,
    /// and the app must not see it (a lone Alt would open the menu bar); its release acts.
    pub(crate) fn right_alt(self: &Rc<Self>, up: bool) -> bool {
        let Ok(settings) = self.settings.try_borrow() else {
            return false;
        };
        let Some(action) = settings.key_action(Mods::NONE, ChordKey::RAlt) else {
            return false;
        };
        drop(settings);
        let (policy, paused) = self
            .session
            .try_borrow()
            .ok()
            .and_then(|s| s.as_ref().map(|s| (s.policy(), s.paused())))
            .unwrap_or((self.policy.get(), false));
        if !allows_key_action(action, policy, paused) {
            return false;
        }
        if up {
            self.trace(&format!("right Alt: {action:?}"));
            let context = self.thread_mgr.borrow().as_ref().and_then(|tm| {
                // SAFETY: plain COM calls on a live thread manager.
                unsafe { tm.GetFocus().and_then(|doc| doc.GetTop()) }.ok()
            });
            match (action, context) {
                (KeyAction::Send, _) => self.send_hangul_shortcut(),
                (_, Some(context)) => {
                    self.act_on(&context, action);
                }
                (_, None) => {}
            }
        }
        true
    }

    /// The Han/Eng key was pressed and is set to send a shortcut: send it.
    fn send_hangul_shortcut(&self) {
        let action = self.settings.borrow().hangul_action;
        if let HangulAction::Send(shortcut) = action {
            self.trace(&format!("sends {shortcut}"));
            send_shortcut(&shortcut);
        }
    }

    fn act_on(self: &Rc<Self>, context: &ITfContext, action: KeyAction) -> bool {
        let key = match action {
            KeyAction::Send => {
                self.send_hangul_shortcut();
                return false; // the release still goes to the app
            }
            KeyAction::Pause => None,
            KeyAction::Flip => {
                let session = self.session();
                if !session.policy().enabled
                    || session.paused()
                    || !(session.is_composing() || session.has_flip_window())
                {
                    return false;
                }
                Some(Key::Cycle)
            }
        };
        self.trace(&format!("key action: {action:?}"));
        run_edit(self, context, move |inner, client| {
            let mut session = inner.session();
            let handled = match key {
                Some(key) => session.handle(key, client),
                None => {
                    session.toggle_pause(client);
                    true
                }
            };
            client.show_hint(session.suggestion().as_deref());
            client.show_candidates(session.candidate_page().as_ref());
            handled
        })
    }

    /// The text field changed: what was being composed stays as shown, the sentence context
    /// starts over, and files edited meanwhile (settings, apps, lexicon) are picked up.
    fn focus_changed(&self) {
        self.ghost.hide();
        self.candidates.hide();
        if let Ok(mut composition) = self.composition.try_borrow_mut() {
            *composition = None;
        }
        let Ok(mut slot) = self.session.try_borrow_mut() else {
            return;
        };
        if let Some(session) = slot.as_mut() {
            session.commit_for_new_context(&mut NoopClient);
        }
        let profile_changed = self.refresh_profile();
        let stamps = Stamps::read();
        if profile_changed {
            *slot = None;
        } else if stamps != self.stamps.get() {
            self.stamps.set(stamps);
            *self.settings.borrow_mut() = Settings::load(Settings::store_path().as_deref());
            self.policy.set(
                AppPolicies::load(AppPolicies::store_path().as_deref()).policy(Some(&self.exe)),
            );
            reload_engines();
            *slot = None; // rebuilt with the new files on the next key
        } else if let Some(session) = slot.as_mut() {
            session.activate(Some(&self.exe));
        }
    }
}

/// Whether `action` is allowed under `policy` and `paused`: disabled or system-IME apps let
/// every key pass through untouched, and a paused field only keeps the pause key so the user can
/// resume.
fn allows_key_action(action: KeyAction, policy: AppPolicy, paused: bool) -> bool {
    if !policy.enabled || policy.use_system_ime {
        return false;
    }
    !paused || action == KeyAction::Pause
}

/// A text field of an app that talks IMM32 (TSF builds a transitory document for it).
pub(crate) fn is_transitory(context: &ITfContext) -> bool {
    unsafe { context.GetStatus() }.is_ok_and(|s| s.dwStaticFlags & TS_SS_TRANSITORY != 0)
}

/// Queues a press of `vk` behind the messages already waiting for the app. Only the press:
/// the user's own key release follows, and held modifiers (Shift for `?`) still apply.
fn press(vk: u32) {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk as u16),
                ..Default::default()
            },
        },
    };
    // SAFETY: one fully initialized INPUT and its size.
    unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
}

/// Runs `work` in a synchronous read/write edit session on `context`. False when the app
/// refused the session (the key then goes to the app as typed).
fn run_edit(
    inner: &Rc<Inner>,
    context: &ITfContext,
    work: impl FnOnce(&Inner, &mut TsfClient) -> bool + 'static,
) -> bool {
    let result = Rc::new(Cell::new(false));
    let (shared, ctx, out) = (inner.clone(), context.clone(), result.clone());
    let edit: ITfEditSession = EditSession::new(move |ec| {
        let mut client = TsfClient {
            ec,
            context: &ctx,
            inner: &shared,
        };
        out.set(work(&shared, &mut client));
    })
    .into();
    // SAFETY: `edit` outlives the call; a synchronous session has finished when this returns.
    let outcome = unsafe {
        context.RequestEditSession(
            inner.client_id.get(),
            &edit,
            TF_CONTEXT_EDIT_CONTEXT_FLAGS(TF_ES_SYNC.0 | TF_ES_READWRITE.0),
        )
    };
    matches!(outcome, Ok(hr) if hr.is_ok()) && result.get()
}

#[implement(
    ITfTextInputProcessorEx,
    ITfThreadMgrEventSink,
    ITfKeyEventSink,
    ITfDisplayAttributeProvider
)]
pub struct TextService {
    inner: Rc<Inner>,
}

impl TextService {
    pub fn new() -> Self {
        crate::OBJECTS.fetch_add(1, Ordering::SeqCst);
        Self {
            inner: Rc::new(Inner::new()),
        }
    }
}

impl TextService_Impl {
    fn activate(&self, tm: &ITfThreadMgr, tid: u32) -> Result<()> {
        let inner = &self.inner;
        *inner.thread_mgr.borrow_mut() = Some(tm.clone());
        inner.client_id.set(tid);
        inner.refresh_profile();
        let sink: ITfCompositionSink = CompositionSink {
            inner: Rc::downgrade(inner),
        }
        .into();
        *inner.comp_sink.borrow_mut() = Some(sink);

        let keys: ITfKeystrokeMgr = tm.cast()?;
        let key_sink: ITfKeyEventSink = self.to_interface();
        // SAFETY: plain COM calls with live interface pointers.
        unsafe { keys.AdviseKeyEventSink(tid, &key_sink, true)? };
        crate::hook::install(inner);

        let source: ITfSource = tm.cast()?;
        let thread_sink: ITfThreadMgrEventSink = self.to_interface();
        inner
            .cookie
            .set(unsafe { source.AdviseSink(&ITfThreadMgrEventSink::IID, &thread_sink)? });

        // An app set to use the system's Korean IME: step aside once this callback is over.
        let policy =
            AppPolicies::load(AppPolicies::store_path().as_deref()).policy(Some(&inner.exe));
        inner.policy.set(policy);
        if policy.use_system_ime {
            inner.trace("handing over to the system Korean IME");
            crate::delegate::hand_over();
        }

        // The underline is cosmetic: a failure here just means no underline.
        if let Ok(categories) = unsafe {
            CoCreateInstance::<_, ITfCategoryMgr>(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)
        } {
            if let Ok(atom) = unsafe { categories.RegisterGUID(&GUID_DISPLAY_ATTRIBUTE) } {
                inner.da_atom.set(atom);
            }
        }
        Ok(())
    }
}

impl Drop for TextService {
    fn drop(&mut self) {
        crate::OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ITfTextInputProcessor_Impl for TextService_Impl {
    fn Activate(&self, ptim: Ref<ITfThreadMgr>, tid: u32) -> Result<()> {
        self.ActivateEx(ptim, tid, 0)
    }

    fn Deactivate(&self) -> Result<()> {
        guard(|| {
            let inner = &self.inner;
            inner.ghost.destroy();
            inner.candidates.destroy();
            crate::hook::remove();
            if let Ok(mut slot) = inner.session.try_borrow_mut() {
                if let Some(session) = slot.as_mut() {
                    session.commit_for_new_context(&mut NoopClient);
                }
            }
            if let Some(tm) = inner.thread_mgr.borrow_mut().take() {
                if let Ok(keys) = tm.cast::<ITfKeystrokeMgr>() {
                    let _ = unsafe { keys.UnadviseKeyEventSink(inner.client_id.get()) };
                }
                if let Ok(source) = tm.cast::<ITfSource>() {
                    let _ = unsafe { source.UnadviseSink(inner.cookie.get()) };
                }
            }
            *inner.composition.borrow_mut() = None;
            *inner.comp_sink.borrow_mut() = None;
            inner.client_id.set(0);
            Ok(())
        })
    }
}

impl ITfTextInputProcessorEx_Impl for TextService_Impl {
    fn ActivateEx(&self, ptim: Ref<ITfThreadMgr>, tid: u32, _flags: u32) -> Result<()> {
        guard(|| {
            let tm = ptim.ok()?.clone();
            self.activate(&tm, tid)
        })
    }
}

impl ITfThreadMgrEventSink_Impl for TextService_Impl {
    fn OnInitDocumentMgr(&self, _pdim: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }
    fn OnUninitDocumentMgr(&self, _pdim: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }
    fn OnSetFocus(&self, focus: Ref<ITfDocumentMgr>, _previous: Ref<ITfDocumentMgr>) -> Result<()> {
        guard(|| {
            // Focus "moving" to the document that already has it is no text field change.
            let raw = focus.ok().map_or(0, |d| d.as_raw() as usize);
            if raw != 0 && self.inner.last_focus.replace(raw) == raw {
                self.inner.trace("focus: same document");
                return Ok(());
            }
            self.inner.last_focus.set(raw);
            self.inner.trace("focus: new document");
            self.inner.focus_changed();
            Ok(())
        })
    }
    fn OnPushContext(&self, _pic: Ref<ITfContext>) -> Result<()> {
        Ok(())
    }
    fn OnPopContext(&self, _pic: Ref<ITfContext>) -> Result<()> {
        Ok(())
    }
}

impl ITfKeyEventSink_Impl for TextService_Impl {
    fn OnSetFocus(&self, _foreground: BOOL) -> Result<()> {
        Ok(())
    }

    fn OnTestKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        let Ok(context) = pic.ok() else {
            return Ok(BOOL(0));
        };
        Ok(guard_bool(|| {
            self.inner.test_key_down(context, wparam.0 as u32, lparam.0)
        }))
    }

    fn OnTestKeyUp(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        // TSF calls OnKeyUp only for a release we say we take, and we never take one (the app
        // has to see it): a lone modifier that is an assigned key (RAlt as the Han/Eng key) acts
        // here. `pending_modifier` makes sure it acts once if OnKeyUp follows anyway.
        if let Ok(context) = pic.ok() {
            let _ = guard_bool(|| self.inner.key_up(context, wparam.0 as u32, lparam.0));
        }
        Ok(BOOL(0))
    }

    fn OnKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        let vk = wparam.0 as u32;
        if self.inner.eaten_in_test.take() == Some(vk) {
            return Ok(BOOL(1)); // already handled when TSF asked
        }
        let Ok(context) = pic.ok() else {
            return Ok(BOOL(0));
        };
        Ok(guard_bool(|| self.inner.key_down(context, vk, lparam.0)))
    }

    fn OnKeyUp(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        if let Ok(context) = pic.ok() {
            let _ = guard_bool(|| self.inner.key_up(context, wparam.0 as u32, lparam.0));
        }
        Ok(BOOL(0)) // the app still gets the release
    }

    fn OnPreservedKey(&self, _pic: Ref<ITfContext>, _guid: *const GUID) -> Result<BOOL> {
        Ok(BOOL(0))
    }
}

impl ITfDisplayAttributeProvider_Impl for TextService_Impl {
    fn EnumDisplayAttributeInfo(&self) -> Result<IEnumTfDisplayAttributeInfo> {
        Ok(display::enumerate())
    }

    fn GetDisplayAttributeInfo(&self, guid: *const GUID) -> Result<ITfDisplayAttributeInfo> {
        // SAFETY: TSF passes a valid GUID pointer.
        if guid.is_null() || unsafe { *guid } != GUID_DISPLAY_ATTRIBUTE {
            return Err(E_INVALIDARG.into());
        }
        Ok(display::info())
    }
}

/// Told when the app ends our composition itself (a click elsewhere, say).
#[implement(ITfCompositionSink)]
struct CompositionSink {
    inner: Weak<Inner>,
}

impl ITfCompositionSink_Impl for CompositionSink_Impl {
    fn OnCompositionTerminated(&self, _ec: u32, _composition: Ref<ITfComposition>) -> Result<()> {
        guard(|| {
            if let Some(inner) = self.inner.upgrade() {
                inner.trace("composition ended by app");
                inner.ghost.hide();
                inner.candidates.hide();
                if let Ok(mut composition) = inner.composition.try_borrow_mut() {
                    *composition = None;
                }
                // The text on screen stays as the app has it; only our state starts over.
                if let Ok(mut slot) = inner.session.try_borrow_mut() {
                    if let Some(session) = slot.as_mut() {
                        session.commit_for_new_context(&mut NoopClient);
                    }
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_actions_respect_app_policy_and_pause() {
        let standard = AppPolicy::STANDARD;
        assert!(allows_key_action(KeyAction::Send, standard, false));
        assert!(allows_key_action(KeyAction::Flip, standard, false));
        assert!(allows_key_action(KeyAction::Pause, standard, false));

        // Pausing lets Han/Eng shortcuts and flips pass through, while keeping resume.
        assert!(!allows_key_action(KeyAction::Send, standard, true));
        assert!(!allows_key_action(KeyAction::Flip, standard, true));
        assert!(allows_key_action(KeyAction::Pause, standard, true));

        let system_ime = AppPolicy {
            use_system_ime: true,
            ..standard
        };
        let disabled = AppPolicy {
            enabled: false,
            ..standard
        };
        for policy in [system_ime, disabled] {
            for action in [KeyAction::Send, KeyAction::Flip, KeyAction::Pause] {
                assert!(!allows_key_action(action, policy, false));
                assert!(!allows_key_action(action, policy, true));
            }
        }
    }
}
