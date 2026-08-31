use memory_rs::internal::injections::{Inject, Injection};

use crate::tweaks::{Defaults, DetourUntyped, TweakBuilder};

use super::{Setting, SettingImpl};

pub struct ToggleBuilder<'b, 'r> {
    tweak_builder: &'r mut TweakBuilder<'b>,
    defaults: Defaults<bool>,
    config_key: Option<String>,
    toggle: Toggle,
}

impl<'b, 'r> ToggleBuilder<'b, 'r> {
    #[must_use]
    pub fn new(
        tweak_builder: &'r mut TweakBuilder<'b>,
        label: impl Into<String>,
        defaults: impl Into<Defaults<bool>>,
    ) -> Self {
        let defaults = defaults.into();
        Self {
            tweak_builder,
            defaults,
            config_key: None,
            toggle: Toggle {
                tooltip: String::new(),
                label: label.into(),
                injections: vec![],
                detours: vec![],
                value_changed_listeners: vec![],
                disabled_predicate: None,
                hotkey: None,
                hotkey_predicate: None,
            },
        }
    }

    #[must_use]
    pub fn tooltip(mut self, tooltip: impl Into<String>) -> Self {
        let mut tooltip: String = tooltip.into();
        if !tooltip.ends_with('\n') {
            tooltip = format!("{tooltip}\n");
        }
        self.toggle.tooltip = tooltip;
        self
    }

    #[must_use]
    pub fn config_key(mut self, config_key: impl Into<String>) -> Self {
        let config_key: String = config_key.into();
        self.config_key = Some(config_key);
        self
    }

    #[must_use]
    pub fn injection(mut self, injection: Injection, invert: bool) -> Self {
        self.toggle.injections.push((injection, invert));
        self
    }

    #[must_use]
    pub fn detour(
        mut self,
        detour: impl DetourUntyped + Send + Sync + 'static,
        invert: bool,
    ) -> Self {
        self.toggle.detours.push((Box::new(detour), invert));
        self
    }

    #[must_use]
    pub fn on_value_changed(mut self, callback: impl FnMut(bool) + Send + Sync + 'static) -> Self {
        self.toggle.value_changed_listeners.push(Box::new(callback));
        self
    }

    #[must_use]
    pub fn hotkey(
        mut self,
        key: hudhook::imgui::Key,
        enabled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.toggle.hotkey = Some(key);
        self.toggle.hotkey_predicate = Some(Box::new(enabled));
        self
    }

    /// Grey out / disable the toggle when `predicate` returns `true`.
    #[must_use]
    pub fn disabled_when(mut self, predicate: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.toggle.disabled_predicate = Some(Box::new(predicate));
        self
    }

    pub fn build(self) -> anyhow::Result<()> {
        self.tweak_builder
            .add_setting(Setting::new(self.toggle, self.defaults, self.config_key))
    }
}

pub struct Toggle {
    label: String,
    tooltip: String,
    injections: Vec<(Injection, bool)>,
    detours: Vec<(Box<dyn DetourUntyped + Send + Sync>, bool)>,
    value_changed_listeners: Vec<Box<dyn FnMut(bool) + Send + Sync>>,
    disabled_predicate: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    hotkey: Option<hudhook::imgui::Key>,
    hotkey_predicate: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl SettingImpl<bool> for Toggle {
    fn constant_render(&mut self, value: &mut bool, ui: &hudhook::imgui::Ui) -> anyhow::Result<()> {
        let io = ui.io();
        if let Some(key) = self.hotkey {
            if !io.want_text_input
                && !io.key_ctrl
                && !io.key_shift
                && !io.key_alt
                && !io.key_super
                && !self
                    .disabled_predicate
                    .as_ref()
                    .is_some_and(|predicate| predicate())
                && self
                    .hotkey_predicate
                    .as_ref()
                    .is_some_and(|predicate| predicate())
                && ui.is_key_pressed_no_repeat(key)
            {
                // Mutate the setting's own value: checkbox, hotkey and Save Config
                // share one state rather than maintaining an out-of-sync copy.
                *value = !*value;
                self.set(*value)?;
            }
        }
        Ok(())
    }

    fn set(&mut self, value: bool) -> anyhow::Result<()> {
        for (injection, invert) in &mut self.injections {
            #[allow(clippy::collapsible_else_if)]
            if value {
                if *invert {
                    injection.remove_injection();
                } else {
                    injection.inject();
                }
            } else {
                if *invert {
                    injection.inject();
                } else {
                    injection.remove_injection();
                }
            }
        }

        for (detour, invert) in &mut self.detours {
            #[allow(clippy::collapsible_else_if)]
            if value {
                if *invert {
                    detour.disable()?;
                } else {
                    detour.enable()?;
                }
            } else {
                if *invert {
                    detour.enable()?;
                } else {
                    detour.disable()?;
                }
            }
        }

        for listener in &mut self.value_changed_listeners {
            listener(value);
        }

        Ok(())
    }

    fn render(
        &mut self,
        value: &mut bool,
        defaults: &Defaults<bool>,
        ui: &hudhook::imgui::Ui,
    ) -> anyhow::Result<()> {
        let disabled = self
            .disabled_predicate
            .as_ref()
            .is_some_and(|predicate| predicate());

        let mut changed = false;
        ui.disabled(disabled, || {
            if ui.checkbox(&self.label, value) {
                changed = true;
            }
        });
        if ui.is_item_hovered() {
            ui.tooltip_text(format!(
                "{}(default: {}, vanilla: {})",
                self.tooltip, defaults.default, defaults.vanilla
            ));
        }
        if changed {
            self.set(*value)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tweaks::settings::SettingUntyped;
    use hudhook::imgui::{Context, Key};

    #[test]
    fn hotkey_is_edge_triggered_and_updates_saved_checkbox_state() {
        let mut context = Context::create();
        context.set_ini_filename(None);
        context.io_mut().display_size = [800., 600.];
        context.io_mut().delta_time = 1. / 60.;
        context.fonts().build_rgba32_texture();
        let toggle = Toggle {
            label: "Test".into(),
            tooltip: String::new(),
            injections: Vec::new(),
            detours: Vec::new(),
            value_changed_listeners: Vec::new(),
            disabled_predicate: None,
            hotkey: Some(Key::F6),
            hotkey_predicate: Some(Box::new(|| true)),
        };
        let mut setting = Setting::new(toggle, Defaults::new(true, false), Some("enabled".into()));
        for (down, expected) in [
            (false, true),
            (true, false),
            (true, false),
            (false, false),
            (true, true),
        ] {
            context.io_mut().add_key_event(Key::F6, down);
            setting.constant_render(context.frame()).unwrap();
            context.render();
            let mut table = toml::value::Table::new();
            setting.save_config(&mut table).unwrap();
            assert_eq!(table["enabled"].as_bool(), Some(expected));
        }
        setting.reset_to_vanilla().unwrap();
        let mut table = toml::value::Table::new();
        setting.save_config(&mut table).unwrap();
        assert_eq!(table["enabled"].as_bool(), Some(false));
    }
}
