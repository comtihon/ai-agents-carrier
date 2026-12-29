//! Google Cloud Pub/Sub over its REST API: publishing, the subscriptions behind
//! `pubsub` triggers, and the events (topics with a schema) triggers can name.
//!
//! The steps themselves (`pubsub`, `pubsub_publish`) are carrier-steps'.

mod client;
mod events;
mod subscriber;
#[cfg(test)]
mod tests;

pub use client::{PubsubClient, PUBSUB_API};
pub use events::{EventChanges, EventDefinition, EventList, EventSummary, Events, LegacyEvent, NewEvent};
pub use subscriber::{events_of, Subscriber, SubscriberConfig};
