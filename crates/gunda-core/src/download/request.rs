use std::fmt;

use url::Url;

use super::{ExecutionSelection, ResourceKind};

/// Defines how a request header value must be handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderSensitivity {
    /// The value may appear in diagnostic output.
    Public,

    /// The value must be redacted from diagnostic output.
    Sensitive,
}

/// Header required to reproduce a remote request.
#[derive(Clone, PartialEq, Eq)]
pub struct RequestHeader {
    name: String,
    value: String,
    sensitivity: HeaderSensitivity,
}

impl RequestHeader {
    pub fn new(
        name: impl Into<String>,
        value: impl Into<String>,
        sensitivity: HeaderSensitivity,
    ) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            sensitivity,
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the original header value.
    ///
    /// Callers must respect `sensitivity()` and must not log sensitive values.
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }

    #[must_use]
    pub const fn sensitivity(&self) -> HeaderSensitivity {
        self.sensitivity
    }

    #[must_use]
    pub const fn is_sensitive(&self) -> bool {
        matches!(self.sensitivity, HeaderSensitivity::Sensitive)
    }
}

impl fmt::Debug for RequestHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let displayed_value = match self.sensitivity {
            HeaderSensitivity::Public => self.value.as_str(),
            HeaderSensitivity::Sensitive => "[REDACTED]",
        };

        f.debug_struct("RequestHeader")
            .field("name", &self.name)
            .field("value", &displayed_value)
            .field("sensitivity", &self.sensitivity)
            .finish()
    }
}

/// Information required to reproduce a remote request.
///
/// It has no `Debug`: URLs may carry signed query parameters.
#[derive(Clone, PartialEq, Eq)]
pub struct RequestContext {
    url: Url,
    headers: Vec<RequestHeader>,
    selection: Option<ExecutionSelection>,
    companion: Option<Url>,
    expected_kind: Option<ResourceKind>,
}

impl RequestContext {
    #[must_use]
    pub fn new(url: Url, headers: Vec<RequestHeader>) -> Self {
        Self {
            url,
            headers,
            selection: None,
            companion: None,
            expected_kind: None,
        }
    }

    /// The executing engine owns the meaning.
    #[must_use]
    pub fn with_selection(mut self, selection: ExecutionSelection) -> Self {
        self.selection = Some(selection);

        self
    }

    /// A second resource whose track is muxed into the same output.
    #[must_use]
    pub fn with_companion(mut self, companion: Url) -> Self {
        self.companion = Some(companion);

        self
    }

    /// Records the resource kind known before inspection, such as a captured stream.
    #[must_use]
    pub const fn with_expected_kind(mut self, kind: ResourceKind) -> Self {
        self.expected_kind = Some(kind);

        self
    }

    #[must_use]
    pub const fn url(&self) -> &Url {
        &self.url
    }

    #[must_use]
    pub fn headers(&self) -> &[RequestHeader] {
        &self.headers
    }

    #[must_use]
    pub const fn selection(&self) -> Option<&ExecutionSelection> {
        self.selection.as_ref()
    }

    #[must_use]
    pub const fn companion(&self) -> Option<&Url> {
        self.companion.as_ref()
    }

    #[must_use]
    pub const fn expected_kind(&self) -> Option<ResourceKind> {
        self.expected_kind
    }

    #[must_use]
    pub fn has_sensitive_headers(&self) -> bool {
        self.headers.iter().any(RequestHeader::is_sensitive)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ExecutionSelection, HeaderSensitivity, RequestContext, RequestHeader, ResourceKind,
    };
    use url::Url;

    #[test]
    fn sensitive_header_value_is_redacted_from_debug_output() {
        let header = RequestHeader::new(
            "Authorization",
            "Bearer secret-token",
            HeaderSensitivity::Sensitive,
        );

        let output = format!("{header:?}");

        assert!(output.contains("Authorization"));
        assert!(output.contains("[REDACTED]"));
        assert!(!output.contains("secret-token"));
    }

    #[test]
    fn request_context_reports_sensitive_headers() {
        let request = RequestContext::new(
            Url::parse("https://example.com/file").expect("URL must be valid"),
            vec![RequestHeader::new(
                "Cookie",
                "session=secret",
                HeaderSensitivity::Sensitive,
            )],
        );

        assert!(request.has_sensitive_headers());
        assert_eq!(request.headers().len(), 1);
    }

    #[test]
    fn request_context_carries_an_engine_selection() {
        let selection = ExecutionSelection::new("dash:1:0:1:2000000:1:0:128000").unwrap();
        let request = RequestContext::new(
            Url::parse("https://example.com/manifest.mpd").expect("URL must be valid"),
            Vec::new(),
        )
        .with_selection(selection.clone());

        assert_eq!(request.selection(), Some(&selection));
    }

    #[test]
    fn request_context_carries_the_expected_resource_kind() {
        let request = RequestContext::new(
            Url::parse("https://example.com/video?id=1").expect("URL must be valid"),
            Vec::new(),
        )
        .with_expected_kind(ResourceKind::Hls);

        assert_eq!(request.expected_kind(), Some(ResourceKind::Hls));
    }
}
