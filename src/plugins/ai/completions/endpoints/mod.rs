//! lib/completions/endpoints: the gateways completions go through, one
//! per provider API. Ported: Rails' Fake. The provider endpoints (and
//! with them Endpoints::Base's request loop, retries, audit logs and
//! quota accounting) come with the slice that first calls a provider.

pub mod fake;
