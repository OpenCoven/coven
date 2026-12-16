//! In-memory fixtures. Keys here are service-local and never go on the wire.
use super::ErrorCode;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq)]
pub struct ConversationKey(Uuid);

#[derive(Clone, Copy, PartialEq)]
pub struct MessageKey(Uuid);

pub(crate) struct Message {
    pub key: MessageKey,
    pub sent_at_ms: i64,
    pub text: Option<String>,
}

/// The reader's only source boundary. Rows are scoped to one conversation
/// and visited in stable source order. A source change must be serialized
/// with final reply delivery, including invalidation of issued revisions.
pub(crate) trait Source {
    fn list(&self) -> Result<Vec<(ConversationKey, String)>, ErrorCode>;
    fn visit(
        &self,
        conversation: ConversationKey,
        read: impl FnMut(&Message),
    ) -> Result<(), ErrorCode>;
}

struct Conversation {
    key: ConversationKey,
    label: String,
    messages: Vec<Message>,
}

#[derive(Default)]
pub struct SyntheticSource {
    conversations: Vec<Conversation>,
}

impl SyntheticSource {
    pub fn conversation(&mut self, label: impl Into<String>) -> ConversationKey {
        let key = ConversationKey(Uuid::new_v4());
        self.conversations.push(Conversation {
            key,
            label: label.into(),
            messages: Vec::new(),
        });
        key
    }

    pub fn message(
        &mut self,
        conversation: ConversationKey,
        sent_at_ms: i64,
        text: impl Into<String>,
    ) -> Option<MessageKey> {
        let target = self
            .conversations
            .iter_mut()
            .find(|c| c.key == conversation)?;
        let key = MessageKey(Uuid::new_v4());
        target.messages.push(Message {
            key,
            sent_at_ms,
            text: Some(text.into()),
        });
        Some(key)
    }

    fn find(&mut self, key: MessageKey) -> Option<&mut Message> {
        self.conversations
            .iter_mut()
            .flat_map(|c| &mut c.messages)
            .find(|m| m.key == key)
    }

    pub fn edit(&mut self, key: MessageKey, text: impl Into<String>) {
        if let Some(message) = self.find(key) {
            message.text = Some(text.into());
        }
    }

    pub fn withdraw(&mut self, key: MessageKey) {
        if let Some(message) = self.find(key) {
            message.text = None;
        }
    }

    pub fn remove(&mut self, key: MessageKey) {
        for conversation in &mut self.conversations {
            conversation.messages.retain(|m| m.key != key);
        }
    }
}

impl Source for SyntheticSource {
    fn list(&self) -> Result<Vec<(ConversationKey, String)>, ErrorCode> {
        Ok(self
            .conversations
            .iter()
            .map(|c| (c.key, c.label.clone()))
            .collect())
    }

    fn visit(
        &self,
        conversation: ConversationKey,
        read: impl FnMut(&Message),
    ) -> Result<(), ErrorCode> {
        let selected = self
            .conversations
            .iter()
            .find(|c| c.key == conversation)
            .ok_or(ErrorCode::InvalidConversation)?;
        selected.messages.iter().for_each(read);
        Ok(())
    }
}
