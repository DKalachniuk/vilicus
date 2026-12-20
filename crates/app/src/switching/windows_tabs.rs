//! Expose recent sessions through the Windows shell. Older systems and shells with
//! tab integration disabled still get the normal single Vilicus window.

use std::sync::mpsc::{self, Receiver};

use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    Foundation::TypedEventHandler,
    UI::{
        Shell::{
            WindowTab, WindowTabCloseRequestedEventArgs, WindowTabManager,
            WindowTabSwitchRequestedEventArgs,
        },
        WindowId,
    },
    Win32::System::WinRT::{RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize},
    core::Result,
};

use super::{History, Session};
use crate::{
    header, sidebar,
    tree::{self, MachineView},
};

pub enum Request {
    Switch(Session),
    Close(Session),
}

struct Entry {
    session: Option<Session>,
    tab: WindowTab,
    title: String,
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful RoInitialize on the window thread.
        unsafe { RoUninitialize() };
    }
}

pub struct Tabs {
    manager: WindowTabManager,
    entries: Vec<Entry>,
    active: Option<WindowTab>,
    requests: Receiver<(WindowTab, bool)>,
    switch_token: i64,
    close_token: i64,
    _apartment: Apartment,
}

impl Tabs {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Option<Self> {
        let RawWindowHandle::Win32(window) = cc.window_handle().ok()?.as_raw() else {
            return None;
        };
        Self::open(
            &cc.egui_ctx,
            WindowId {
                Value: window.hwnd.get() as u64,
            },
        )
        .ok()
        .flatten()
    }

    fn open(ctx: &egui::Context, window: WindowId) -> Result<Option<Self>> {
        // SAFETY: eframe owns this thread's Win32 window and pumps STA messages.
        unsafe { RoInitialize(RO_INIT_SINGLETHREADED)? };
        let apartment = Apartment;
        if !WindowTabManager::IsSupported()? {
            return Ok(None);
        }
        let manager = WindowTabManager::GetForWindow(window)?;
        // Shell callbacks can be on any thread. Resolve identity on the UI thread,
        // ignoring requests for tabs removed in the meantime.
        let (send, requests) = mpsc::channel();
        let switch = send.clone();
        let wake = ctx.clone();
        let switch_token = manager.TabSwitchRequested(&TypedEventHandler::<
            _,
            WindowTabSwitchRequestedEventArgs,
        >::new(move |_, args| {
            let _ = switch.send((args.ok()?.Tab()?, false));
            wake.request_repaint();
            Ok(())
        }))?;
        let wake = ctx.clone();
        let close_token = manager
            .TabCloseRequested(
                &TypedEventHandler::<_, WindowTabCloseRequestedEventArgs>::new(move |_, args| {
                    let _ = send.send((args.ok()?.Tab()?, true));
                    wake.request_repaint();
                    Ok(())
                }),
            )
            .inspect_err(|_| {
                let _ = manager.RemoveTabSwitchRequested(switch_token);
            })?;
        Ok(Some(Self {
            manager,
            entries: Vec::new(),
            active: None,
            requests,
            switch_token,
            close_token,
            _apartment: apartment,
        }))
    }

    pub fn request(&self) -> Option<Request> {
        self.requests
            .try_iter()
            .filter_map(|(tab, close)| {
                let session = self.entries.iter().find(|e| e.tab == tab)?.session?;
                Some(if close {
                    Request::Close(session)
                } else {
                    Request::Switch(session)
                })
            })
            .last()
    }

    pub fn clear(&mut self) {
        let _ = self.manager.Tabs().and_then(|tabs| tabs.Clear());
        self.entries.clear();
        self.active = None;
    }

    pub fn sync(
        &mut self,
        ctx: &egui::Context,
        machines: &[MachineView],
        active: Option<Session>,
        history: &History,
    ) -> Result<()> {
        let wanted = history.recent(active).filter_map(|session @ (m, id)| {
            let machine = machines.get(m)?;
            let info = machine.sessions.iter().find(|s| s.id == id)?;
            let project = info
                .project
                .as_deref()
                .map(|name| (name, info.task.as_deref().unwrap_or(tree::UNTITLED)));
            let title =
                header::header_title(ctx, project, &machine.name, &sidebar::display_name(info));
            Some((Some(session), title))
        });
        self.update(active, wanted.collect())
    }

    fn update(
        &mut self,
        active: Option<Session>,
        mut wanted: Vec<(Option<Session>, String)>,
    ) -> Result<()> {
        // SetActiveTab needs a live object. Give the window its own entry on the
        // feed or empty pane so the last session remains separately selectable.
        if active.is_none() && !wanted.is_empty() {
            wanted.push((None, "Vilicus".into()));
        }
        // Keep the original WindowTab objects so Windows retains its activation history.
        for i in (0..self.entries.len()).rev() {
            if !wanted.iter().any(|(s, _)| *s == self.entries[i].session) {
                self.manager.Tabs()?.RemoveAt(i as u32)?;
                self.entries.remove(i);
            }
        }
        for (session, title) in wanted {
            if let Some(entry) = self.entries.iter_mut().find(|e| e.session == session) {
                if entry.title != title {
                    entry.tab.SetTitle(&title.as_str().into())?;
                    entry.title = title;
                }
            } else {
                let tab = WindowTab::new()?;
                tab.SetTitle(&title.as_str().into())?;
                self.manager.Tabs()?.Append(&tab)?;
                self.entries.push(Entry {
                    session,
                    tab,
                    title,
                });
            }
        }
        let current = self
            .entries
            .iter()
            .find(|e| e.session == active)
            .map(|e| &e.tab);
        if self.active.as_ref() != current {
            if let Some(tab) = current {
                self.manager.SetActiveTab(tab)?;
            }
            self.active = current.cloned();
        }
        Ok(())
    }
}

impl Drop for Tabs {
    fn drop(&mut self) {
        let _ = self.manager.RemoveTabSwitchRequested(self.switch_token);
        let _ = self.manager.RemoveTabCloseRequested(self.close_token);
        self.clear();
    }
}

#[test]
#[ignore = "requires an interactive desktop with Windows tab support"]
fn hidden_window_smoke() {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW,
    };
    // SAFETY: a private, hidden window of the built-in STATIC class on this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            windows_sys::w!("STATIC"),
            null(),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            200,
            100,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        )
    };
    assert!(!hwnd.is_null());
    let mut tabs = Tabs::open(&egui::Context::default(), WindowId { Value: hwnd as u64 })
        .unwrap()
        .expect("shell tab support");
    let list = tabs.manager.Tabs().unwrap();
    let a = Some((0, vilicus_client::Uuid::nil()));
    let b = Some((1, vilicus_client::Uuid::nil()));
    tabs.update(a, vec![(a, "A".into()), (b, "B".into())])
        .unwrap();
    assert_eq!(list.Size().unwrap(), 2);
    let tab = list.GetAt(1).unwrap();
    tabs.update(b, vec![(b, "Renamed".into())]).unwrap();
    assert_eq!(tab, list.GetAt(0).unwrap());
    assert_eq!(tab.Title().unwrap(), "Renamed");
    tabs.update(None, vec![(b, "Renamed".into())]).unwrap();
    assert_eq!(list.Size().unwrap(), 2);
    assert_eq!(list.GetAt(1).unwrap().Title().unwrap(), "Vilicus");
    tabs.update(b, vec![(b, "Renamed".into())]).unwrap();
    assert_eq!(list.Size().unwrap(), 1);
    assert_eq!(tabs.active.as_ref(), Some(&tab));
    tabs.clear();
    assert_eq!(list.Size().unwrap(), 0);
    drop(list);
    drop(tab);
    drop(tabs);
    // SAFETY: the test created this window on this thread.
    unsafe {
        DestroyWindow(hwnd);
    }
}
