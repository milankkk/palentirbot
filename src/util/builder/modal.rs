use twilight_model::{
    channel::message::component::{Component, Label, TextInput, TextInputStyle},
    http::interaction::InteractionResponseData,
};

pub struct ModalBuilder {
    custom_id: Option<String>,
    inputs: Vec<(String, TextInput)>,
    title: Option<String>,
}

impl ModalBuilder {
    #[allow(deprecated)]
    fn text_input(custom_id: String) -> TextInput {
        TextInput {
            custom_id,
            id: None,
            label: None,
            max_length: None,
            min_length: None,
            placeholder: None,
            required: Some(true),
            style: TextInputStyle::Short,
            value: None,
        }
    }

    pub fn new(component_id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            custom_id: None,
            inputs: vec![(label.into(), Self::text_input(component_id.into()))],
            title: None,
        }
    }

    pub fn add_input(mut self, component_id: impl Into<String>, label: impl Into<String>) -> Self {
        self.inputs
            .push((label.into(), Self::text_input(component_id.into())));

        self
    }

    pub fn required(mut self, required: bool) -> Self {
        if let Some((_, last)) = self.inputs.last_mut() {
            last.required = Some(required);
        }

        self
    }

    pub fn max_len(mut self, len: u16) -> Self {
        if let Some((_, last)) = self.inputs.last_mut() {
            last.max_length = Some(len);
        }

        self
    }

    pub fn min_len(mut self, len: u16) -> Self {
        if let Some((_, last)) = self.inputs.last_mut() {
            last.min_length = Some(len);
        }

        self
    }

    pub fn modal_id(mut self, custom_id: impl Into<String>) -> Self {
        self.custom_id = Some(custom_id.into());

        self
    }

    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        if let Some((_, last)) = self.inputs.last_mut() {
            last.placeholder = Some(placeholder.into());
        }

        self
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());

        self
    }

    /// Use this as default input. Renders the placeholder useless.
    pub fn value(mut self, value: impl Into<String>) -> Self {
        if let Some((_, last)) = self.inputs.last_mut() {
            last.value = Some(value.into());
        }

        self
    }

    pub fn build(self) -> InteractionResponseData {
        let custom_id = self.custom_id.expect("must use `ModalBuilder::modal_id`");
        let title = self.title.expect("must use `ModalBuilder::title`");

        let rows = self
            .inputs
            .into_iter()
            .map(|(label, input)| {
                Component::Label(Label {
                    component: Box::new(Component::TextInput(input)),
                    description: None,
                    id: None,
                    label,
                })
            })
            .collect();

        InteractionResponseData {
            components: Some(rows),
            custom_id: Some(custom_id),
            title: Some(title),
            ..Default::default()
        }
    }
}
