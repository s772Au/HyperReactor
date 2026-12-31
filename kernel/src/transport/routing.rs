//! Multi-provider routing and declared model capabilities.
//!
//! One `ModelTransport` may serve several provider endpoints. Each route names
//! the provider rules (`ProviderConfig`: endpoint, allowed models and efforts,
//! output cap and tool policy), declares which input modalities the route can
//! accept, and carries the transport that writes to that endpoint. Requests are
//! matched by `(provider, model)`; a mismatch is rejected before any stream is
//! opened and is never sent to another route or to a default account.

use super::{
    CancelToken, EventSink, ModelCapacity, ModelRequest, ModelTransport, ProviderConfig,
    TransportEvent, request::dispatch_body,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Input modalities a route accepts. The legacy default keeps text, image and
/// pre-rolled video frames, and refuses raw audio as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelCapabilities {
    pub text: bool,
    pub image: bool,
    pub video: bool,
    pub audio: bool,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self::legacy()
    }
}

impl ModelCapabilities {
    pub const fn legacy() -> Self {
        Self {
            text: true,
            image: true,
            video: true,
            audio: false,
        }
    }
    pub const fn all() -> Self {
        Self {
            text: true,
            image: true,
            video: true,
            audio: true,
        }
    }
    pub const fn text_only() -> Self {
        Self {
            text: true,
            image: false,
            video: false,
            audio: false,
        }
    }
}

/// The kind of content a block carries, as a capability check sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputModality {
    Text,
    Image,
    Video,
    Audio,
}

impl InputModality {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }
}

impl ModelCapabilities {
    pub const fn supports(self, modality: InputModality) -> bool {
        match modality {
            InputModality::Text => self.text,
            InputModality::Image => self.image,
            InputModality::Video => self.video,
            InputModality::Audio => self.audio,
        }
    }
}

/// One provider endpoint: its validation rules, declared capabilities and the
/// transport that actually writes the request to it.
#[derive(Clone)]
pub struct ModelRoute {
    pub provider: ProviderConfig,
    pub capabilities: ModelCapabilities,
    pub transport: Arc<dyn ModelTransport + Send + Sync>,
}

impl ModelRoute {
    pub fn new(
        provider: ProviderConfig,
        capabilities: ModelCapabilities,
        transport: Arc<dyn ModelTransport + Send + Sync>,
    ) -> Self {
        Self {
            provider,
            capabilities,
            transport,
        }
    }

    /// Whether this route serves the pair. A provider with a model list serves
    /// only those models; `None` accepts any model.
    pub fn serves(&self, provider: &str, model: &str) -> bool {
        if self.provider.name != provider {
            return false;
        }
        match &self.provider.models {
            Some(rules) => rules.iter().any(|rule| rule.name == model),
            None => true,
        }
    }
}

impl std::fmt::Debug for ModelRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelRoute")
            .field("provider", &self.provider.name)
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

/// Routes requests by `(provider, model)` to that endpoint's transport.
pub struct ModelRouter {
    routes: Vec<ModelRoute>,
    // Empty on the default path. Otherwise indexed in the same order as routes.
    capacities: Vec<Vec<ModelCapacity>>,
}

impl std::fmt::Debug for ModelRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelRouter")
            .field("routes", &self.routes.len())
            .finish()
    }
}

impl ModelRouter {
    pub fn new(routes: Vec<ModelRoute>) -> Self {
        Self {
            routes,
            capacities: Vec::new(),
        }
    }

    /// Opt in to shared, non-blocking capacity checks. Every pool on a
    /// matching route must have room. Cloning a pool shares it across models,
    /// routers and Hosts in this process. An empty list leaves a route free.
    /// Transports must keep a producer handle for the lifetime of the work.
    pub fn with_capacities(entries: Vec<(ModelRoute, Vec<ModelCapacity>)>) -> Self {
        let (routes, capacities) = entries.into_iter().unzip();
        Self { routes, capacities }
    }

    pub fn routes(&self) -> &[ModelRoute] {
        &self.routes
    }

    pub fn route(&self, provider: &str, model: &str) -> Option<&ModelRoute> {
        self.select(provider, model).map(|(route, _)| route)
    }

    fn select(&self, provider: &str, model: &str) -> Option<(&ModelRoute, &[ModelCapacity])> {
        let (index, route) = self
            .routes
            .iter()
            .enumerate()
            .find(|(_, route)| route.serves(provider, model))?;
        let capacities = self.capacities.get(index).map_or(&[][..], Vec::as_slice);
        Some((route, capacities))
    }

    pub fn capabilities(&self, provider: &str, model: &str) -> Option<ModelCapabilities> {
        self.route(provider, model).map(|route| route.capabilities)
    }
}

impl ModelTransport for ModelRouter {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.stream_dispatch(req.into(), cancel, sink);
    }

    fn reserve_dispatch(&self, dispatch: &mut super::DispatchRequest) -> Result<(), String> {
        let req = &dispatch.request;
        let (route, capacities) = self.select(&req.provider, &req.model).ok_or_else(|| {
            format!(
                "no model route for provider `{}` model `{}`",
                req.provider, req.model
            )
        })?;
        dispatch.reserve(capacities, |request| {
            route.transport.reserve_dispatch(request)
        })
    }

    fn stream_dispatch(
        &self,
        mut dispatch: super::DispatchRequest,
        cancel: CancelToken,
        mut sink: EventSink,
    ) {
        let req = &dispatch.request;
        let Some((route, capacities)) = self.select(&req.provider, &req.model) else {
            let _ = sink.send(TransportEvent::Failed {
                error: format!(
                    "no model route for provider `{}` model `{}`",
                    req.provider, req.model
                ),
            });
            cancel.acknowledge();
            return;
        };
        if let Err(error) = dispatch_body(&route.provider, req) {
            let _ = sink.send(TransportEvent::Failed {
                error: error.to_string(),
            });
            cancel.acknowledge();
            return;
        }
        // Direct streams bypass Host preflight. A prepared stream already
        // holds the same permits and is never charged a second time.
        if let Err(error) = sink.accept_reservations(&mut dispatch, capacities) {
            let _ = sink.send(TransportEvent::Failed { error });
            cancel.acknowledge();
            return;
        }
        route.transport.stream_dispatch(dispatch, cancel, sink);
    }

    fn route_ok(&self, provider: &str, model: &str) -> Result<(), String> {
        if self.route(provider, model).is_some() {
            Ok(())
        } else {
            Err(format!(
                "no model route for provider `{provider}` model `{model}`"
            ))
        }
    }

    fn check_request(&self, req: &ModelRequest) -> Result<(), String> {
        self.checked_route(req)?.transport.check_request(req)
    }

    fn supports_shared_dispatch(&self, provider: &str, model: &str) -> bool {
        self.route(provider, model)
            .is_some_and(|route| route.transport.supports_shared_dispatch(provider, model))
    }

    fn sends_tools(&self, provider: &str, model: &str) -> Option<bool> {
        // Ask the route's real transport, not its routing config: an embedded
        // custom transport may serialize under a different policy.
        self.route(provider, model)
            .and_then(|route| route.transport.sends_tools(provider, model))
    }

    fn check_dispatch(&self, req: &mut super::DispatchRequest) -> Result<(), String> {
        self.checked_route(&req.request)?.transport.check_dispatch(req)
    }

    fn capabilities(&self, provider: &str, model: &str) -> Option<ModelCapabilities> {
        self.route(provider, model).map(|route| route.capabilities)
    }
}

impl ModelRouter {
    fn checked_route(&self, req: &ModelRequest) -> Result<&ModelRoute, String> {
        let route = self
            .route(&req.provider, &req.model)
            .ok_or_else(|| {
                format!(
                    "no model route for provider `{}` model `{}`",
                    req.provider, req.model
                )
            })?;
        dispatch_body(&route.provider, req).map_err(|error| error.to_string())?;
        Ok(route)
    }
}
