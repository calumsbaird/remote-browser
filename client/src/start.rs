//! The start page: what a new native tab shows instead of a blank page, when the host knows
//! profiles. It lists the tabs open on the host, to pick one up, and the host's profiles and
//! browsers, to open a tab in one; a profile can be made, made the default, or quit here. The
//! panel's Profile section moves the tab on screen to another profile.
use std::rc::Rc;

use rb_proto::ToHost;
use wasm_bindgen::prelude::*;
use web_sys::{Element, HtmlElement, HtmlInputElement, HtmlSelectElement, KeyboardEvent, MouseEvent};

use crate::{el, listen, App};

impl App {
    pub(crate) fn wire_start(self: Rc<Self>) -> Result<(), JsValue> {
        let url: HtmlInputElement = el(&self.doc, "start-url")?;
        let a = self.clone();
        let u = url.clone();
        listen::<KeyboardEvent>(url.as_ref(), "keydown", false, move |e| {
            if e.key() == "Enter" && !u.value().trim().is_empty() {
                e.prevent_default();
                let profile = a.select_value("start-profile");
                let to = u.value().trim().to_string();
                u.set_value("");
                a.open_in(profile, None, Some(to));
            }
        });
        let a = self.clone();
        listen::<MouseEvent>(el::<HtmlElement>(&self.doc, "new-go")?.as_ref(), "click", false, move |_| a.make_profile());
        let a = self.clone();
        listen::<KeyboardEvent>(el::<HtmlElement>(&self.doc, "new-name")?.as_ref(), "keydown", false, move |e| {
            if e.key() == "Enter" {
                e.prevent_default();
                a.make_profile();
            }
        });
        let a = self.clone();
        listen::<MouseEvent>(el::<HtmlElement>(&self.doc, "start-close")?.as_ref(), "click", false, move |_| a.show_start(false));
        // The panel: the start page, a new native tab, this tab's profile, and the default.
        let a = self.clone();
        listen::<MouseEvent>(el::<HtmlElement>(&self.doc, "start-open")?.as_ref(), "click", false, move |_| {
            a.set_panel(false);
            a.send(ToHost::Browsers);
            a.show_start(true);
        });
        let a = self.clone();
        listen::<MouseEvent>(el::<HtmlElement>(&self.doc, "tab-new")?.as_ref(), "click", false, move |_| {
            let loc = a.win.location();
            let href = format!("{}{}{}", loc.origin().unwrap_or_default(), loc.pathname().unwrap_or_default(), loc.search().unwrap_or_default());
            if let Ok(Some(w)) = a.win.open_with_url_and_target(&href, "_blank") {
                let _ = w.set_opener(&JsValue::NULL);
            }
        });
        let a = self.clone();
        let sel: HtmlSelectElement = el(&self.doc, "profile-select")?;
        listen::<web_sys::Event>(sel.as_ref(), "change", false, move |_| {
            // The same page, in the other profile: its logins and cookies, not this one's.
            let Some(p) = a.select_value("profile-select") else { return };
            if a.profile.borrow().as_deref() == Some(p.as_str()) {
                return;
            }
            let url = a.want_url.borrow().clone();
            a.set_panel(false);
            a.open_in(Some(p), None, url);
        });
        let a = self.clone();
        listen::<MouseEvent>(el::<HtmlElement>(&self.doc, "profile-default")?.as_ref(), "click", false, move |_| {
            if let Some(p) = a.select_value("profile-select") {
                a.send(ToHost::SetDefault { profile: p });
            }
        });
        Ok(())
    }

    fn select_value(&self, id: &str) -> Option<String> {
        let v = self.doc.get_element_by_id(id)?.dyn_into::<HtmlSelectElement>().ok()?.value();
        (!v.is_empty()).then_some(v)
    }

    /// Show a remote tab in this native tab: `tab`, else a new one at `url`, in `profile` (the
    /// default where `None`). The profile's browser starts if it is not running.
    pub(crate) fn open_in(&self, profile: Option<String>, tab: Option<String>, url: Option<String>) {
        self.deciding.set(false);
        *self.profile.borrow_mut() = profile;
        *self.tab.borrow_mut() = tab;
        *self.want_url.borrow_mut() = url.filter(|u| !u.trim().is_empty());
        self.remember();
        self.show_start(false);
        let _ = self.keys.focus();
        self.bind_tab();
    }

    fn make_profile(&self) {
        let (Some(name), browser) = (self.doc.get_element_by_id("new-name").and_then(|e| e.dyn_into::<HtmlInputElement>().ok()), self.select_value("new-browser")) else { return };
        let n = name.value().trim().to_string();
        if n.is_empty() {
            let _ = name.focus();
            return;
        }
        name.set_value("");
        // Opened here once the host lists it.
        *self.pending_new.borrow_mut() = Some(n.clone());
        self.send(ToHost::NewProfile { name: n, browser: browser.unwrap_or_default() });
    }

    fn start_showing(&self) -> bool {
        self.doc.get_element_by_id("start").map(|e| !e.class_list().contains("hide")).unwrap_or(false)
    }

    pub(crate) fn show_start(&self, on: bool) {
        let Some(s) = self.doc.get_element_by_id("start") else { return };
        if on == self.start_showing() {
            return;
        }
        let _ = s.class_list().toggle_with_force("hide", !on);
        // While it shows, the page's pictures are not needed. With a tab under it, it can go back.
        let bound = self.profile.borrow().is_some() || self.tab.borrow().is_some();
        if let Some(c) = self.doc.get_element_by_id("start-close") {
            let _ = c.class_list().toggle_with_force("hide", !bound);
        }
        if on {
            self.start_note("");
            self.doc.set_title("Start · remote-browser");
            if let Some(u) = self.doc.get_element_by_id("start-url").and_then(|e| e.dyn_into::<HtmlElement>().ok()) {
                let _ = u.focus();
            }
        } else {
            let _ = self.keys.focus();
        }
    }

    pub(crate) fn start_note(&self, text: &str) {
        if let Some(e) = self.doc.get_element_by_id("start-note") {
            e.set_text_content(Some(text));
        }
    }

    fn make(&self, tag: &str, class: &str, text: &str) -> Option<Element> {
        let e = self.doc.create_element(tag).ok()?;
        if !class.is_empty() {
            let _ = e.set_attribute("class", class);
        }
        if !text.is_empty() {
            e.set_text_content(Some(text));
        }
        Some(e)
    }

    fn button(self: &Rc<Self>, class: &str, text: &str, f: impl Fn(&Rc<App>) + 'static) -> Option<Element> {
        let b = self.make("button", class, text)?;
        let a = self.clone();
        listen::<MouseEvent>(b.as_ref(), "click", false, move |e| {
            e.stop_propagation();
            f(&a)
        });
        Some(b)
    }

    /// Fill a `<select>` with (value, label) pairs, keeping `selected`.
    fn fill_select(&self, id: &str, items: &[(String, String)], selected: &str) {
        let Some(sel) = self.doc.get_element_by_id(id).and_then(|e| e.dyn_into::<HtmlSelectElement>().ok()) else { return };
        sel.set_text_content(None);
        for (v, label) in items {
            if let Some(o) = self.make("option", "", label) {
                let _ = o.set_attribute("value", v);
                let _ = sel.append_child(&o);
            }
        }
        sel.set_value(selected);
    }

    /// Draw the start page and the panel's Profile section from what the host said.
    pub(crate) fn render_start(self: &Rc<Self>) {
        let Some(b) = self.browsers.borrow().clone() else { return };
        if let Some(sec) = self.doc.get_element_by_id("profiles") {
            let _ = sec.class_list().remove_1("hide");
        }
        let default = b.default.clone();
        let current = self.profile.borrow().clone().unwrap_or_else(|| default.clone());
        let names: Vec<(String, String)> = b
            .profiles
            .iter()
            .map(|p| (p.name.clone(), format!("{} ({}){}", p.name, p.label, if p.name == default { ", default" } else { "" })))
            .collect();
        self.fill_select("start-profile", &names, &default);
        self.fill_select("profile-select", &names, &current);
        if let Some(d) = self.doc.get_element_by_id("profile-default") {
            let _ = d.class_list().toggle_with_force("hide", current == default);
        }
        let mut kinds = vec![(String::new(), "The host's own choice".to_string())];
        kinds.extend(b.installed.iter().map(|k| (k.id.clone(), k.label.clone())));
        let keep = self.select_value("new-browser").unwrap_or_default();
        self.fill_select("new-browser", &kinds, &keep);

        // Open tabs, newest profile first, to pick up where you left off.
        if let Some(list) = self.doc.get_element_by_id("start-tabs") {
            list.set_text_content(None);
            let shown_tabs = b.tabs.iter().filter(|t| !(t.url == "about:blank" && t.title.is_empty() || t.url.is_empty()));
            let mut any = false;
            for t in shown_tabs {
                any = true;
                let (profile, id) = (t.profile.clone(), t.id.clone());
                let Some(card) = self.button("card", "", move |a| a.open_in(Some(profile.clone()), Some(id.clone()), None)) else { continue };
                let title = if t.title.is_empty() { t.url.as_str() } else { t.title.as_str() };
                if let Some(e) = self.make("span", "title", title) {
                    let _ = card.append_child(&e);
                }
                if let Some(e) = self.make("span", "mut small", &t.url) {
                    let _ = card.append_child(&e);
                }
                let here = self.tab.borrow().as_deref() == Some(t.id.as_str());
                let tags = format!("{}{}", t.profile, if here { " · this tab" } else if t.shown { " · open in another tab" } else { "" });
                if let Some(e) = self.make("span", "badge", &tags) {
                    let _ = card.append_child(&e);
                }
                let _ = list.append_child(&card);
            }
            if !any {
                if let Some(e) = self.make("p", "mut", "No tabs are open on the host.") {
                    let _ = list.append_child(&e);
                }
            }
        }

        // Profiles, most recently used first.
        if let Some(list) = self.doc.get_element_by_id("start-profiles") {
            list.set_text_content(None);
            let mut ps = b.profiles.clone();
            ps.sort_by(|x, y| (y.name == default).cmp(&(x.name == default)).then(y.used.cmp(&x.used)));
            for p in &ps {
                let name = p.name.clone();
                let Some(card) = self.make("div", "card", "") else { continue };
                if let Some(e) = self.make("span", "title", &p.name) {
                    let _ = card.append_child(&e);
                }
                let state = if p.starting {
                    "starting"
                } else if p.running {
                    "running"
                } else {
                    "not running"
                };
                let tags = format!("{} · {state}{}", p.label, if p.name == default { " · default" } else { "" });
                if let Some(e) = self.make("span", "mut small", &tags) {
                    let _ = card.append_child(&e);
                }
                let Some(row) = self.make("div", "nav", "") else { continue };
                let n = name.clone();
                if let Some(btn) = self.button("plain", "New tab", move |a| a.open_in(Some(n.clone()), None, Some("about:blank".into()))) {
                    let _ = row.append_child(&btn);
                }
                if p.name != default {
                    let n = name.clone();
                    if let Some(btn) = self.button("plain", "Make default", move |a| a.send(ToHost::SetDefault { profile: n.clone() })) {
                        let _ = row.append_child(&btn);
                    }
                }
                if p.running {
                    let n = name.clone();
                    if let Some(btn) = self.button("plain", "Quit", move |a| a.send(ToHost::Quit { profile: n.clone() })) {
                        let _ = row.append_child(&btn);
                    }
                }
                let _ = card.append_child(&row);
                let _ = list.append_child(&card);
            }
        }

        // Browsers installed that no profile uses yet: one click makes a profile in it, and opens it.
        if let Some(list) = self.doc.get_element_by_id("start-browsers") {
            list.set_text_content(None);
            let unused: Vec<_> = b.installed.iter().filter(|k| !b.profiles.iter().any(|p| p.browser == k.id || p.label == k.label)).collect();
            if let Some(h) = self.doc.get_element_by_id("start-browsers-h") {
                let _ = h.class_list().toggle_with_force("hide", unused.is_empty());
            }
            for k in unused {
                let (id, label) = (k.id.clone(), k.label.clone());
                let taken = b.profiles.iter().any(|p| p.name.eq_ignore_ascii_case(&label));
                let name = if taken { format!("{label} 2") } else { label.clone() };
                if let Some(btn) = self.button("plain", &format!("Open {label}"), move |a| {
                    *a.pending_new.borrow_mut() = Some(name.clone());
                    a.send(ToHost::NewProfile { name: name.clone(), browser: id.clone() });
                }) {
                    let _ = list.append_child(&btn);
                }
            }
        }
    }
}
