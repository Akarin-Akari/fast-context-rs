// Node writes even empty content strings. Preserve their wire presence.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Metadata {
    #[prost(string, required, tag = "1")]
    pub app: String,
    #[prost(string, required, tag = "2")]
    pub version: String,
    #[prost(string, required, tag = "3")]
    pub key: String,
    #[prost(string, required, tag = "4")]
    pub language: String,
    #[prost(string, optional, tag = "5")]
    pub system: Option<String>,
    #[prost(string, required, tag = "7")]
    pub ls_version: String,
    #[prost(string, optional, tag = "8")]
    pub cpu: Option<String>,
    #[prost(string, required, tag = "12")]
    pub client: String,
    #[prost(string, optional, tag = "21")]
    pub jwt: Option<String>,
    #[prost(bytes, required, tag = "30")]
    pub flags: Vec<u8>,
}
#[derive(Clone, PartialEq, prost::Message)]
pub struct JwtRequest {
    #[prost(message, required, tag = "1")]
    pub metadata: Metadata,
}
#[derive(Clone, PartialEq, prost::Message)]
pub struct RateRequest {
    #[prost(message, required, tag = "1")]
    pub metadata: Metadata,
    #[prost(string, required, tag = "3")]
    pub model: String,
}
#[derive(Clone, PartialEq, prost::Message)]
pub struct StreamRequest {
    #[prost(message, required, tag = "1")]
    pub metadata: Metadata,
    #[prost(message, repeated, tag = "2")]
    pub messages: Vec<ChatMessage>,
    #[prost(string, required, tag = "3")]
    pub tools: String,
}
#[derive(Clone, PartialEq, prost::Message)]
pub struct ChatMessage {
    #[prost(uint32, required, tag = "2")]
    pub role: u32,
    #[prost(string, required, tag = "3")]
    pub content: String,
    #[prost(message, optional, tag = "6")]
    pub call: Option<ToolCall>,
    #[prost(string, optional, tag = "7")]
    pub reference: Option<String>,
}
#[derive(Clone, PartialEq, prost::Message)]
pub struct ToolCall {
    #[prost(string, required, tag = "1")]
    pub id: String,
    #[prost(string, required, tag = "2")]
    pub name: String,
    #[prost(string, required, tag = "3")]
    pub arguments: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn build_jwt_from_scratch() {
        let request = JwtRequest {
            metadata: Metadata {
                app: "windsurf".into(),
                version: "1.48.2".into(),
                key: "fixture-key".into(),
                language: "en".into(),
                ls_version: "1.9544.35".into(),
                client: "windsurf".into(),
                flags: vec![0, 1],
                ..Default::default()
            },
        };
        let wire = include_bytes!("../tests/fixtures/GetUserJwt.bin");
        assert_eq!(request.encode_to_vec(), wire);
        assert_eq!(JwtRequest::decode(&wire[..]).unwrap(), request);
    }
    #[test]
    fn empty_assistant_content_is_present() {
        let msg = ChatMessage {
            role: 2,
            ..Default::default()
        };
        assert_eq!(msg.encode_to_vec(), [0x10, 2, 0x1a, 0]);
        assert!(ChatMessage::decode(&[0x1a, 1, 255][..]).is_err());
    }
}
