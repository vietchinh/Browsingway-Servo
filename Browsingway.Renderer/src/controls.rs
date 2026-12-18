//! UI that Servo leaves to the embedder: `<select>` popups and alert/confirm/prompt.
//!
//! They are forwarded to the plugin, which draws them with ImGui and answers with
//! SelectResult/DialogResult. Context menus are suppressed (like upstream), colour and
//! file pickers are dismissed.

use bw_protocol::{
    DialogKind, DialogResultMessage, Guid, HideControlMessage, RpcCall, SelectOption, SelectResultMessage,
    ShowDialogMessage, ShowSelectMessage,
};
use servo::{EmbedderControl, EmbedderControlId, SelectElementOptionOrOptgroup, SimpleDialog};

enum Pending {
    Select(servo::SelectElement),
    Dialog(SimpleDialog),
}

#[derive(Default)]
pub struct Controls {
    next_id: u64,
    pending: Vec<PendingControl>,
}

/// A control the plugin is showing: our id (in the messages) and Servo's.
struct PendingControl {
    id: u64,
    servo_id: EmbedderControlId,
    control: Pending,
}

impl Controls {
    /// Takes ownership of a control Servo wants shown; returns the message for the plugin.
    pub fn show(&mut self, guid: Guid, control: EmbedderControl) -> Option<RpcCall> {
        let servo_id = control.id();
        self.next_id += 1;
        let id = self.next_id;
        let call = match control {
            EmbedderControl::SelectElement(select) => {
                let message = select_message(guid, id, &select);
                self.pending.push(PendingControl { id, servo_id, control: Pending::Select(select) });
                RpcCall { show_select: Some(Box::new(message)), ..Default::default() }
            }
            EmbedderControl::SimpleDialog(dialog) => {
                let (kind, default_value) = match &dialog {
                    SimpleDialog::Alert(_) => (DialogKind::Alert, None),
                    SimpleDialog::Confirm(_) => (DialogKind::Confirm, None),
                    SimpleDialog::Prompt(prompt) => (DialogKind::Prompt, Some(prompt.current_value().to_owned())),
                };
                let message = ShowDialogMessage {
                    guid: guid.to_vec(),
                    control_id: id,
                    kind,
                    message: Some(dialog.message().to_owned()),
                    default_value,
                };
                self.pending.push(PendingControl { id, servo_id, control: Pending::Dialog(dialog) });
                RpcCall { show_dialog: Some(Box::new(message)), ..Default::default() }
            }
            EmbedderControl::ContextMenu(menu) => {
                menu.dismiss();
                return None;
            }
            EmbedderControl::FilePicker(picker) => {
                picker.dismiss();
                return None;
            }
            // Dropping a colour picker answers with its current colour; IME needs no UI.
            EmbedderControl::ColorPicker(_) | EmbedderControl::InputMethod(_) => return None,
        };
        Some(call)
    }

    /// Servo no longer needs a control (e.g. the page navigated away).
    pub fn hide(&mut self, guid: Guid, servo_id: EmbedderControlId) -> Option<RpcCall> {
        let hidden = self.remove_where(|pending| pending.servo_id == servo_id)?;
        Some(RpcCall {
            hide_control: Some(Box::new(HideControlMessage { guid: guid.to_vec(), control_id: hidden.id })),
            ..Default::default()
        })
    }

    pub fn select_result(&mut self, result: &SelectResultMessage) {
        if let Some(Pending::Select(mut select)) = self.take(result.control_id) {
            if result.submitted {
                let ids = result.selected.iter().flatten().filter_map(|&i| usize::try_from(i).ok()).collect();
                select.select(ids);
            }
            select.submit();
        }
    }

    pub fn dialog_result(&mut self, result: &DialogResultMessage) {
        if let Some(Pending::Dialog(dialog)) = self.take(result.control_id) {
            match (dialog, result.confirmed) {
                (SimpleDialog::Prompt(mut prompt), true) => {
                    prompt.set_current_value(result.value.as_deref().unwrap_or_default());
                    prompt.confirm();
                }
                (dialog, true) => dialog.confirm(),
                (dialog, false) => dialog.dismiss(),
            }
        }
    }

    fn take(&mut self, id: u64) -> Option<Pending> {
        self.remove_where(|pending| pending.id == id).map(|pending| pending.control)
    }

    fn remove_where(&mut self, matches: impl Fn(&PendingControl) -> bool) -> Option<PendingControl> {
        let index = self.pending.iter().position(matches)?;
        Some(self.pending.remove(index))
    }
}

fn select_message(guid: Guid, id: u64, select: &servo::SelectElement) -> ShowSelectMessage {
    let option = |o: &servo::SelectElementOption| SelectOption {
        label: Some(o.label.clone()),
        index: o.id as i32,
        disabled: o.is_disabled,
        is_group: false,
    };
    let options = select
        .options()
        .iter()
        .flat_map(|entry| match entry {
            SelectElementOptionOrOptgroup::Option(o) => vec![option(o)],
            SelectElementOptionOrOptgroup::Optgroup { label, options } => {
                std::iter::once(SelectOption { label: Some(label.clone()), index: -1, disabled: true, is_group: true })
                    .chain(options.iter().map(option))
                    .collect()
            }
        })
        .collect();
    let rect = select.position();
    ShowSelectMessage {
        guid: guid.to_vec(),
        control_id: id,
        x: rect.min.x,
        y: rect.min.y,
        width: rect.width(),
        height: rect.height(),
        options: Some(options),
        selected: Some(select.selected_options().into_iter().map(|i| i as i32).collect()),
        multiple: select.allow_select_multiple(),
    }
}
