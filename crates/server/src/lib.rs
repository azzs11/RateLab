//! Axum server for the rate limiter: a Tower [`layer::RateLimitLayer`] on real routes,
//! IETF `RateLimit` headers, a local or Redis [`backend::Backend`], and metrics; plus
//! two layers for overload: an adaptive [`concurrency::ConcurrencyLimitLayer`] and an
//! [`admission::AdmissionLayer`] that also shares the backend fairly between callers.

#![forbid(unsafe_code)]

pub mod admission;
pub mod app;
pub mod backend;
pub mod capacity;
pub mod concurrency;
pub mod headers;
pub mod layer;
pub mod llm;
pub mod metrics;
pub mod strategy;
