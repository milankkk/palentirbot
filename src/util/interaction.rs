use eyre::{ContextCompat, Result};
use twilight_model::{
    application::interaction::{
        application_command::CommandData,
        message_component::MessageComponentInteractionData,
        modal::{ModalInteractionComponent, ModalInteractionData, ModalInteractionTextInput},
    },
    channel::Message,
    guild::PartialMember,
    id::{
        Id,
        marker::{ChannelMarker, GuildMarker, InteractionMarker},
    },
    user::User,
};

use super::Authored;

#[derive(Debug)]
pub struct InteractionCommand {
    pub channel_id: Id<ChannelMarker>,
    #[cfg_attr(not(feature = "ai"), allow(dead_code))]
    pub channel_parent_id: Option<Id<ChannelMarker>>,
    pub data: Box<CommandData>,
    pub guild_id: Option<Id<GuildMarker>>,
    pub id: Id<InteractionMarker>,
    pub member: Option<PartialMember>,
    pub token: String,
    pub user: Option<User>,
}

#[derive(Debug)]
pub struct InteractionComponent {
    pub channel_id: Id<ChannelMarker>,
    pub data: MessageComponentInteractionData,
    pub guild_id: Option<Id<GuildMarker>>,
    pub id: Id<InteractionMarker>,
    pub member: Option<PartialMember>,
    pub message: Message,
    pub token: String,
    pub user: Option<User>,
}

#[derive(Debug)]
pub struct InteractionModal {
    pub channel_id: Id<ChannelMarker>,
    pub data: ModalInteractionData,
    pub guild_id: Option<Id<GuildMarker>>,
    pub id: Id<InteractionMarker>,
    pub member: Option<PartialMember>,
    pub message: Option<Message>,
    pub token: String,
    pub user: Option<User>,
}

/// Collect every text input submitted in a modal, flattening action rows and labels.
pub fn modal_text_inputs(data: &ModalInteractionData) -> Vec<&ModalInteractionTextInput> {
    fn walk<'a>(
        component: &'a ModalInteractionComponent,
        out: &mut Vec<&'a ModalInteractionTextInput>,
    ) {
        match component {
            ModalInteractionComponent::ActionRow(row) => {
                for child in &row.components {
                    walk(child, out);
                }
            }
            ModalInteractionComponent::Label(label) => walk(&label.component, out),
            ModalInteractionComponent::TextInput(input) => out.push(input),
            _ => {}
        }
    }

    let mut out = Vec::new();
    for component in &data.components {
        walk(component, &mut out);
    }
    out
}

macro_rules! impl_authored {
    ($($ty:ty,)*) => {
        $(
            impl Authored for $ty {
                fn channel_id(&self) -> Id<ChannelMarker> {
                    self.channel_id
                }

                fn guild_id(&self) -> Option<Id<GuildMarker>> {
                    self.guild_id
                }

                fn user(&self) -> Result<&User> {
                    self.member
                        .as_ref()
                        .and_then(|member| member.user.as_ref())
                        .or(self.user.as_ref())
                        .context("event was expected to contain member or user but contained neither")
                }
            }
        )*
    };
}

impl_authored! {
    InteractionCommand,
    InteractionComponent,
    InteractionModal,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_modal_text_inputs_supports_action_row_and_label() {
        let row_payload: ModalInteractionData = serde_json::from_value(serde_json::json!({
            "custom_id": "test_modal",
            "components": [
                {
                    "type": 1,
                    "id": 1,
                    "components": [
                        {
                            "type": 4,
                            "id": 2,
                            "custom_id": "page_num",
                            "value": "42"
                        }
                    ]
                }
            ]
        }))
        .expect("action-row modal deserializes");

        let inputs = modal_text_inputs(&row_payload);
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].custom_id, "page_num");
        assert_eq!(inputs[0].value, "42");

        let label_payload: ModalInteractionData = serde_json::from_value(serde_json::json!({
            "custom_id": "test_modal_v2",
            "components": [
                {
                    "type": 18,
                    "id": 10,
                    "component": {
                        "type": 4,
                        "id": 11,
                        "custom_id": "setting_val",
                        "value": "hello"
                    }
                }
            ]
        }))
        .expect("label modal deserializes");

        let inputs_v2 = modal_text_inputs(&label_payload);
        assert_eq!(inputs_v2.len(), 1);
        assert_eq!(inputs_v2[0].custom_id, "setting_val");
        assert_eq!(inputs_v2[0].value, "hello");
    }
}
