//! Picks the `OpenRouter` providers a reply is sent to.
//!
//! Each provider serving the model is scored by what the reply is expected to
//! cost multiplied by how long it is expected to take, so being a tenth cheaper
//! weighs as much as being a tenth faster.
//!
//! The provider that served the conversation last still holds its prompt in a
//! cache, so for as long as that cache is warm it is priced at its cache
//! discount and every other provider at full price. It is thereby only left for
//! one that wins even when it has to read the whole prompt anew.

use core::cmp::Reverse;
use core::num::ParseFloatError;
use jiff::{SignedDuration, Timestamp};
use rig::agent::CompletionCall;
use rig::completion::Usage;
use serde::{Deserialize, Serialize};

use crate::constants::MAX_TOKENS;

/// How long after a reply its provider is expected to still hold the prompt in
/// its cache.
const CACHE_WINDOW: SignedDuration = SignedDuration::from_hours(1);

/// The share of requests, in percent, a provider must have answered lately to be
/// considered while a healthier one exists.
const MIN_UPTIME: f64 = 90.0;

/// How many of the latest replies the expected reply length is averaged over.
const RECENT_REPLIES: usize = 5;

/// The reply length, in tokens, expected of a conversation without any replies.
const DEFAULT_COMPLETION: f64 = 400.0;

/// The cached share of the prompt expected of a conversation that has not yet
/// read from a cache.
const DEFAULT_CACHED: f64 = 0.9;

/// The time to first token, in milliseconds, assumed when no provider has one measured.
const DEFAULT_LATENCY: f64 = 1000.0;

/// The output tokens per second assumed when no provider has them measured.
const DEFAULT_THROUGHPUT: f64 = 30.0;

/// The lowest cost a reply is scored at, in US dollars, so that free providers
/// are still told apart by their speed.
const MIN_COST: f64 = 1e-12;

/// One provider's endpoint serving a model.
#[derive(Debug, Clone, Deserialize)]
pub struct Endpoint {
    /// The slug naming this endpoint in a request, for example `baidu/fp8`.
    tag: String,
    /// The name a completion reports as its provider, for example `Baidu`.
    provider_name: String,
    /// How many tokens fit in a request, prompt and reply together.
    context_length: u64,
    /// What the endpoint charges.
    pricing: Pricing,
    /// The time to first token in milliseconds, if measured lately.
    latency_last_30m: Option<Percentiles>,
    /// The output tokens per second, if measured lately.
    throughput_last_30m: Option<Percentiles>,
    /// The percentage of requests that succeeded, if there were any lately.
    uptime_last_30m: Option<f64>,
}

/// What an endpoint charges per token.
#[derive(Debug, Clone, Copy, Deserialize)]
struct Pricing {
    /// The price of an input token.
    prompt: Usd,
    /// The price of an output token.
    completion: Usd,
    /// The price of an input token read from the cache, if it is discounted.
    input_cache_read: Option<Usd>,
}

/// An amount of US dollars, which `OpenRouter` writes as a string.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "String")]
struct Usd(f64);

impl TryFrom<String> for Usd {
    type Error = ParseFloatError;

    fn try_from(amount: String) -> Result<Self, Self::Error> {
        amount.parse().map(Self)
    }
}

/// The distribution of a measurement.
#[derive(Debug, Clone, Copy, Deserialize)]
struct Percentiles {
    /// The median.
    p50: f64,
}

/// How a reply was generated, kept on the reply so that the next one can be
/// sent to the provider holding the conversation in its cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Generation {
    /// The model that wrote the reply.
    pub model: String,
    /// The ID of the character the prompt was written for. A prompt opens with
    /// its character, so no other character's prompt shares its cache.
    pub character: String,
    /// The slug of the endpoint that served the reply, if it is known.
    pub provider: Option<String>,
    /// When the reply finished.
    pub at: Timestamp,
    /// The tokens the reply used, unless it was cut off before they were reported.
    pub tokens: Option<TokenCounts>,
}

/// The tokens a reply used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    /// The tokens of the whole prompt.
    pub prompt: u32,
    /// The tokens of the prompt that were read from the provider's cache.
    pub cached: u32,
    /// The tokens of the reply.
    pub completion: u32,
}

impl TokenCounts {
    /// Reads the counts out of a reported `usage`, unless nothing was reported.
    fn reported(usage: &Usage) -> Option<Self> {
        let saturated = |count: u64| u32::try_from(count).unwrap_or(u32::MAX);
        usage.has_values().then(|| Self {
            prompt: saturated(usage.input_tokens),
            cached: saturated(usage.cached_input_tokens),
            completion: saturated(usage.output_tokens),
        })
    }
}

/// A reply about to be requested.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// The model that will write the reply.
    pub model: &'a str,
    /// The ID of the character the prompt is written for.
    pub character: &'a str,
    /// Roughly how many tokens the prompt takes up.
    pub prompt: u32,
}

/// The tokens a reply is expected to use.
#[derive(Debug, Clone, Copy)]
struct TokenProfile {
    /// The tokens of the prompt.
    prompt: u32,
    /// The tokens of the reply.
    completion: f64,
    /// The share of the prompt a warm cache serves, from 0 to 1.
    cached: f64,
}

/// How fast an endpoint answers.
#[derive(Debug, Clone, Copy)]
struct Speed {
    /// The time to first token in milliseconds.
    latency: f64,
    /// The output tokens per second.
    throughput: f64,
}

impl Endpoint {
    /// The slug naming this endpoint in a request.
    pub const fn tag(&self) -> &str {
        self.tag.as_str()
    }

    /// The percentage of requests that succeeded lately, assuming the best of an
    /// endpoint without any.
    fn uptime(&self) -> f64 {
        self.uptime_last_30m.unwrap_or(100.0)
    }

    /// The US dollars a reply is expected to cost, reading the cached share of
    /// the prompt at a discount only when the cache is `warm`.
    fn cost(&self, profile: &TokenProfile, warm: bool) -> f64 {
        let full = self.pricing.prompt.0;
        let discounted = self.pricing.input_cache_read.map_or(full, |price| price.0);
        let cached = if warm { profile.cached } else { 0.0_f64 };
        let input = cached.mul_add(discounted, (1.0 - cached) * full);
        f64::from(profile.prompt).mul_add(input, profile.completion * self.pricing.completion.0)
    }

    /// The seconds a reply is expected to take, counting the share of requests
    /// that fail as time lost to another try.
    fn seconds(&self, profile: &TokenProfile, unmeasured: Speed) -> f64 {
        let latency = self
            .latency_last_30m
            .map_or(unmeasured.latency, |stats| stats.p50);
        let throughput = self
            .throughput_last_30m
            .map_or(unmeasured.throughput, |stats| stats.p50);
        (latency / 1000.0 + profile.completion / throughput) / (self.uptime() / 100.0).max(0.01)
    }
}

/// The endpoints to try for `request`, best first, given how the replies of its
/// conversation were generated.
///
/// Empty when no endpoint fits the prompt.
pub fn route(
    endpoints: &[Endpoint],
    generations: &[Generation],
    request: Request<'_>,
    now: Timestamp,
) -> Vec<Endpoint> {
    rank(
        endpoints,
        &token_profile(generations, request.prompt),
        warm_provider(generations, request, now),
    )
}

/// Sorts the usable `endpoints` by their expected cost and time, best first.
///
/// When one of them is the `warm` provider, the others are priced without a cache.
/// When none is, every cache is equally cold now and equally warm from the next
/// reply on, so all are priced with one.
fn rank(endpoints: &[Endpoint], profile: &TokenProfile, warm: Option<&str>) -> Vec<Endpoint> {
    let mut usable = usable(endpoints, profile.prompt);
    let unmeasured = slowest(&usable);
    let holder = warm.filter(|tag| usable.iter().any(|endpoint| endpoint.tag == *tag));
    let score = |endpoint: &Endpoint| {
        let is_warm = holder.is_none_or(|tag| endpoint.tag == tag);
        endpoint.cost(profile, is_warm).max(MIN_COST) * endpoint.seconds(profile, unmeasured)
    };
    usable.sort_by(|left, right| score(left).total_cmp(&score(right)));
    usable
}

/// The `endpoints` that fit a prompt of `prompt` tokens and its reply, without
/// the unreliable ones unless nothing else is left.
fn usable(endpoints: &[Endpoint], prompt: u32) -> Vec<Endpoint> {
    let needed = u64::from(prompt).saturating_add(MAX_TOKENS);
    let (healthy, unreliable): (Vec<Endpoint>, Vec<Endpoint>) = endpoints
        .iter()
        .filter(|endpoint| endpoint.context_length >= needed)
        .cloned()
        .partition(|endpoint| endpoint.uptime() >= MIN_UPTIME);
    if healthy.is_empty() {
        unreliable
    } else {
        healthy
    }
}

/// The slowest speed measured among `endpoints`, which one without measurements
/// is assumed to have, so that it can only win on price.
fn slowest(endpoints: &[Endpoint]) -> Speed {
    Speed {
        latency: endpoints
            .iter()
            .filter_map(|endpoint| endpoint.latency_last_30m)
            .map(|stats| stats.p50)
            .reduce(f64::max)
            .unwrap_or(DEFAULT_LATENCY),
        throughput: endpoints
            .iter()
            .filter_map(|endpoint| endpoint.throughput_last_30m)
            .map(|stats| stats.p50)
            .reduce(f64::min)
            .unwrap_or(DEFAULT_THROUGHPUT),
    }
}

/// The slug of the provider expected to still hold the conversation in its
/// cache, if any.
fn warm_provider<'a>(
    generations: &'a [Generation],
    request: Request<'_>,
    now: Timestamp,
) -> Option<&'a str> {
    generations
        .iter()
        .filter(|past| past.model == request.model && past.character == request.character)
        .filter(|past| now.duration_since(past.at) < CACHE_WINDOW)
        .filter_map(|past| Some((past.at, past.provider.as_deref()?)))
        .max_by_key(|(at, _)| *at)
        .map(|(_, provider)| provider)
}

/// The tokens a reply to a prompt of `prompt` tokens is expected to use, going by
/// the conversation's latest replies.
fn token_profile(generations: &[Generation], prompt: u32) -> TokenProfile {
    let mut latest: Vec<&Generation> = generations.iter().collect();
    latest.sort_by_key(|past| Reverse(past.at));
    // a new turn's context repeats the reply it answers
    latest.dedup();
    let counts: Vec<TokenCounts> = latest.iter().filter_map(|past| past.tokens).collect();
    let (total, replies) = counts
        .iter()
        .take(RECENT_REPLIES)
        .fold((0.0_f64, 0.0_f64), |(total, replies), tokens| {
            (total + f64::from(tokens.completion), replies + 1.0_f64)
        });
    TokenProfile {
        prompt,
        completion: if counts.is_empty() {
            DEFAULT_COMPLETION
        } else {
            total / replies
        },
        cached: counts
            .iter()
            .find(|tokens| tokens.cached > 0)
            .map_or(DEFAULT_CACHED, |tokens| {
                f64::from(tokens.cached) / f64::from(tokens.prompt.max(tokens.cached))
            }),
    }
}

/// Describes a reply that `character` got from `model` at `now` after its request
/// was sent along `route`, where `finished` is the model's closing report, if it
/// got that far.
pub fn generation(
    route: &[Endpoint],
    model: &str,
    character: &str,
    finished: Option<&CompletionCall>,
    now: Timestamp,
) -> Generation {
    let reported =
        finished.and_then(|call| call.raw.pointer("/additional_params/provider")?.as_str());
    // a provider can have several endpoints, and the best one was asked first
    let served = route
        .iter()
        .find(|endpoint| reported.is_none_or(|name| endpoint.provider_name == name));
    Generation {
        model: model.to_owned(),
        character: character.to_owned(),
        provider: served.map(|endpoint| endpoint.tag.clone()),
        at: now,
        tokens: finished.and_then(|call| TokenCounts::reported(&call.usage)),
    }
}

/// Tests for the provider pick.
#[cfg(test)]
mod tests {
    use super::{
        CACHE_WINDOW, DEFAULT_CACHED, DEFAULT_COMPLETION, DEFAULT_LATENCY, DEFAULT_THROUGHPUT,
        Endpoint, Generation, Percentiles, Pricing, Request, Speed, TokenCounts, TokenProfile, Usd,
        generation, rank, route, slowest, token_profile, warm_provider,
    };
    use crate::constants::MAX_TOKENS;
    use jiff::{SignedDuration, Timestamp};
    use rig::agent::CompletionCall;
    use rig::completion::Usage;

    /// The tokens most tests expect a reply to use.
    const PROFILE: TokenProfile = TokenProfile {
        prompt: 20_000,
        completion: 400.0,
        cached: 0.9,
    };

    /// The reply most tests are about to request.
    const REQUEST: Request<'_> = Request {
        model: "vendor/model",
        character: "harry",
        prompt: 20_000,
    };

    /// A speed no measured endpoint falls back on.
    const UNMEASURED: Speed = Speed {
        latency: 1.0,
        throughput: 1.0,
    };

    /// Asserts that `actual` is `expected`, up to rounding.
    fn assert_close(actual: f64, expected: f64, what: &str) {
        assert!(
            (actual - expected).abs() < 1e-9_f64,
            "{what}: expected {expected}, got {actual}"
        );
    }

    /// Prices per million tokens for the prompt, the reply, and cached input.
    fn pricing(prompt: f64, completion: f64, cache_read: Option<f64>) -> Pricing {
        Pricing {
            prompt: Usd(prompt / 1e6),
            completion: Usd(completion / 1e6),
            input_cache_read: cache_read.map(|price| Usd(price / 1e6)),
        }
    }

    /// An endpoint of middling price and speed, discounting cached input to a tenth.
    fn endpoint(tag: &str) -> Endpoint {
        Endpoint {
            tag: tag.to_owned(),
            provider_name: tag.to_uppercase(),
            context_length: 100_000,
            pricing: pricing(0.1, 0.4, Some(0.01)),
            latency_last_30m: Some(Percentiles { p50: 1000.0 }),
            throughput_last_30m: Some(Percentiles { p50: 50.0 }),
            uptime_last_30m: Some(100.0),
        }
    }

    /// Slightly cheaper than `endpoint`, but not by enough to make up for a cold cache.
    fn slightly_cheaper(tag: &str) -> Endpoint {
        Endpoint {
            pricing: pricing(0.08, 0.4, Some(0.008)),
            ..endpoint(tag)
        }
    }

    /// The slugs of `endpoints`, in order.
    fn tags(endpoints: &[Endpoint]) -> Vec<&str> {
        endpoints.iter().map(Endpoint::tag).collect()
    }

    /// The moment `minutes` after an arbitrary start.
    fn minute(minutes: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH
            .saturating_add(SignedDuration::from_mins(minutes))
            .unwrap_or(Timestamp::UNIX_EPOCH)
    }

    /// A reply to `REQUEST`'s conversation, served by `provider` at `minutes`.
    fn served(provider: &str, minutes: i64) -> Generation {
        Generation {
            model: "vendor/model".to_owned(),
            character: "harry".to_owned(),
            provider: Some(provider.to_owned()),
            at: minute(minutes),
            tokens: None,
        }
    }

    /// Only the cached share of a warm prompt is billed at the cache price, and
    /// an endpoint without a discount bills it all in full.
    #[test]
    fn cost_discounts_the_cached_share_of_a_warm_prompt() {
        let profile = TokenProfile {
            prompt: 1_000_000,
            completion: 100_000.0,
            cached: 0.75,
        };
        let discounting = Endpoint {
            pricing: pricing(4.0, 10.0, Some(1.0_f64)),
            ..endpoint("discounting")
        };
        assert_close(discounting.cost(&profile, true), 2.75, "a warm cache");
        assert_close(discounting.cost(&profile, false), 5.0, "a cold cache");
        let flat = Endpoint {
            pricing: pricing(4.0, 10.0, None),
            ..endpoint("flat")
        };
        assert_close(flat.cost(&profile, true), 5.0, "no cache discount");
    }

    /// A reply takes the wait for its first token plus the time to write it,
    /// stretched by the share of requests that fail.
    #[test]
    fn seconds_add_up_the_wait_the_writing_and_the_failures() {
        let profile = TokenProfile {
            completion: 100.0,
            ..PROFILE
        };
        let flaky = Endpoint {
            latency_last_30m: Some(Percentiles { p50: 3000.0 }),
            uptime_last_30m: Some(50.0_f64),
            ..endpoint("flaky")
        };
        assert_close(flaky.seconds(&profile, UNMEASURED), 10.0, "half fail");
        let down = Endpoint {
            uptime_last_30m: Some(0.0_f64),
            ..endpoint("down")
        };
        assert_close(down.seconds(&profile, UNMEASURED), 300.0, "all fail");
        let unmeasured = Endpoint {
            latency_last_30m: None,
            throughput_last_30m: None,
            uptime_last_30m: None,
            ..endpoint("unmeasured")
        };
        let fallback = Speed {
            latency: 2000.0,
            throughput: 25.0,
        };
        assert_close(unmeasured.seconds(&profile, fallback), 6.0, "no data");
    }

    /// Price and speed weigh the same: twice the price is worth it for more than
    /// twice the speed, and not for less.
    #[test]
    fn rank_trades_price_for_the_same_share_of_time() {
        let timed = |tag: &str, price: f64, latency: f64| Endpoint {
            pricing: pricing(price, 0.0, None),
            latency_last_30m: Some(Percentiles { p50: latency }),
            throughput_last_30m: Some(Percentiles { p50: 1e12 }),
            ..endpoint(tag)
        };
        let ranked = rank(
            &[
                timed("base", 0.1_f64, 1_000.0_f64),
                timed("not worth it", 0.2_f64, 600.0_f64),
                timed("worth it", 0.2_f64, 400.0_f64),
            ],
            &PROFILE,
            None,
        );
        assert_eq!(
            tags(&ranked),
            ["worth it", "base", "not worth it"],
            "the product of price and time decides"
        );
    }

    /// Among free providers, which all cost the same nothing, the fastest wins.
    #[test]
    fn rank_tells_free_providers_apart_by_speed() {
        let free = |tag: &str, latency: f64| Endpoint {
            pricing: pricing(0.0, 0.0, None),
            latency_last_30m: Some(Percentiles { p50: latency }),
            ..endpoint(tag)
        };
        assert_eq!(
            tags(&rank(
                &[free("slow", 9_000.0_f64), free("fast", 100.0_f64)],
                &PROFILE,
                None
            )),
            ["fast", "slow"],
            "the faster free provider comes first"
        );
    }

    /// The provider holding the cache is kept over one that would only be
    /// cheaper with a warm cache of its own.
    #[test]
    fn rank_stays_while_switching_costs_more() {
        let endpoints = [endpoint("holder"), slightly_cheaper("cheaper")];
        assert_eq!(
            tags(&rank(&endpoints, &PROFILE, None)),
            ["cheaper", "holder"],
            "without a warm cache the cheaper one wins"
        );
        assert_eq!(
            tags(&rank(&endpoints, &PROFILE, Some("holder"))),
            ["holder", "cheaper"],
            "a warm cache outweighs a slightly lower price"
        );
    }

    /// The provider holding the cache is left for one that wins even though it
    /// has to read the whole prompt at full price.
    #[test]
    fn rank_switches_when_it_pays_off_with_a_cold_cache() {
        let bargain = Endpoint {
            pricing: pricing(0.005, 0.02, None),
            ..endpoint("bargain")
        };
        assert_eq!(
            tags(&rank(
                &[endpoint("holder"), bargain],
                &PROFILE,
                Some("holder")
            )),
            ["bargain", "holder"],
            "a low enough price beats the warm cache"
        );
        let stalled = Endpoint {
            latency_last_30m: Some(Percentiles { p50: 60_000.0 }),
            ..endpoint("holder")
        };
        assert_eq!(
            tags(&rank(
                &[stalled, endpoint("fine")],
                &PROFILE,
                Some("holder")
            )),
            ["fine", "holder"],
            "a stalled provider is left despite its warm cache"
        );
    }

    /// When the provider holding the cache cannot be used, the rest are priced
    /// with warm caches, as they will have from the next reply on.
    #[test]
    fn rank_ignores_a_holder_that_is_gone() {
        let undiscounted = Endpoint {
            pricing: pricing(0.08, 0.4, None),
            ..endpoint("undiscounted")
        };
        assert_eq!(
            tags(&rank(
                &[undiscounted, endpoint("discounted")],
                &PROFILE,
                Some("gone")
            )),
            ["discounted", "undiscounted"],
            "the cache discount counts although the first prompt is pricier"
        );
    }

    /// An endpoint that fails too often or cannot fit the prompt and its reply is
    /// left out, at exactly the limits.
    #[test]
    fn rank_leaves_out_unusable_endpoints() {
        let needed = u64::from(PROFILE.prompt).saturating_add(MAX_TOKENS);
        let sized = |tag: &str, context_length: u64| Endpoint {
            context_length,
            ..endpoint(tag)
        };
        let reliable = |tag: &str, uptime: f64| Endpoint {
            uptime_last_30m: Some(uptime),
            ..endpoint(tag)
        };
        let endpoints = [
            sized("fits", needed),
            sized("small", needed.saturating_sub(1)),
            reliable("healthy", 90.0_f64),
            reliable("flaky", 89.9_f64),
        ];
        let ranked = rank(&endpoints, &PROFILE, None);
        assert_eq!(
            tags(&ranked),
            ["fits", "healthy"],
            "only the usable endpoints are left"
        );
    }

    /// An unreliable endpoint is still better than none, unlike one that cannot
    /// fit the prompt.
    #[test]
    fn rank_falls_back_to_unreliable_endpoints() {
        let flaky = Endpoint {
            uptime_last_30m: Some(40.0_f64),
            ..endpoint("flaky")
        };
        let small = Endpoint {
            context_length: 1,
            ..endpoint("small")
        };
        assert_eq!(
            tags(&rank(&[small, flaky], &PROFILE, None)),
            ["flaky"],
            "the endpoint that fits is kept"
        );
    }

    /// Endpoints without measurements are assumed to be as slow as the slowest
    /// measured one, or to have the defaults when none is measured.
    #[test]
    fn slowest_takes_the_worst_of_each_measurement() {
        let measured = |latency: f64, throughput: f64| Endpoint {
            latency_last_30m: Some(Percentiles { p50: latency }),
            throughput_last_30m: Some(Percentiles { p50: throughput }),
            ..endpoint("measured")
        };
        let worst = slowest(&[
            measured(500.0_f64, 20.0_f64),
            measured(4_000.0_f64, 80.0_f64),
        ]);
        assert_close(worst.latency, 4000.0, "the longest wait");
        assert_close(worst.throughput, 20.0, "the lowest throughput");
        let unknown = slowest(&[]);
        assert_close(unknown.latency, DEFAULT_LATENCY, "the default wait");
        assert_close(
            unknown.throughput,
            DEFAULT_THROUGHPUT,
            "the default throughput",
        );
    }

    /// The latest provider holds the cache, until the cache window has passed.
    #[test]
    fn warm_provider_is_the_latest_within_the_cache_window() {
        let past = [served("older", 0), served("latest", 10), served("old", 5)];
        assert_eq!(
            warm_provider(&past, REQUEST, minute(11)),
            Some("latest"),
            "the provider of the latest reply is picked"
        );
        let expiry = minute(10)
            .saturating_add(CACHE_WINDOW)
            .unwrap_or(Timestamp::MAX);
        assert_eq!(
            warm_provider(&past, REQUEST, expiry),
            None,
            "its cache is cold once the window has passed"
        );
    }

    /// A reply by another model, for another character, or from an unknown
    /// provider says nothing about who holds the prompt.
    #[test]
    fn warm_provider_only_counts_replies_sharing_the_prompt() {
        let past = [
            served("holder", 1),
            Generation {
                model: "vendor/other".to_owned(),
                ..served("other model", 2)
            },
            Generation {
                character: "sally".to_owned(),
                ..served("other character", 3)
            },
            Generation {
                provider: None,
                ..served("unknown", 4)
            },
        ];
        assert_eq!(
            warm_provider(&past, REQUEST, minute(5)),
            Some("holder"),
            "the unrelated replies are passed over"
        );
    }

    /// The expected reply length is the average of the latest five, and the
    /// cached share that of the latest reply that read from a cache. A reply
    /// listed twice counts once.
    #[test]
    fn token_profile_goes_by_the_latest_replies() {
        let used = |minutes: i64, cached: u32, completion: u32| Generation {
            tokens: Some(TokenCounts {
                prompt: 1000,
                cached,
                completion,
            }),
            ..served("provider", minutes)
        };
        let past = [
            used(1, 900, 9000),
            used(2, 500, 100),
            used(3, 800, 200),
            used(4, 0, 300),
            used(5, 0, 400),
            used(6, 0, 500),
            used(6, 0, 500),
            served("cut off", 7),
        ];
        let profile = token_profile(&past, 1234);
        assert_eq!(profile.prompt, 1234, "the prompt is the one given");
        assert_close(profile.completion, 300.0, "the average reply");
        assert_close(profile.cached, 0.8, "the cached share");
    }

    /// A conversation without any measured replies gets the defaults.
    #[test]
    fn token_profile_guesses_without_replies() {
        let profile = token_profile(&[], 1);
        assert_close(profile.completion, DEFAULT_COMPLETION, "the reply length");
        assert_close(profile.cached, DEFAULT_CACHED, "the cached share");
    }

    /// The conversation's past decides the route: its provider is kept while the
    /// cache is warm and reconsidered once it is cold.
    #[test]
    fn route_follows_the_conversation() {
        let endpoints = [endpoint("holder"), slightly_cheaper("cheaper")];
        let past = [served("holder", 0)];
        assert_eq!(
            tags(&route(&endpoints, &past, REQUEST, minute(59))),
            ["holder", "cheaper"],
            "a warm cache keeps the provider"
        );
        assert_eq!(
            tags(&route(&endpoints, &past, REQUEST, minute(60))),
            ["cheaper", "holder"],
            "a cold cache frees the pick"
        );
    }

    /// Builds the closing report of a reply served by the provider named `name`.
    fn finished_by(name: &str) -> CompletionCall {
        let mut usage = Usage::new();
        usage.input_tokens = 1000;
        usage.cached_input_tokens = 800;
        usage.output_tokens = u64::MAX;
        CompletionCall::new(0, usage)
            .with_raw(serde_json::json!({ "additional_params": { "provider": name } }))
    }

    /// A finished reply is recorded with the endpoint that served it, the best
    /// ranked one when its provider has several, and the tokens it used.
    #[test]
    fn generation_records_who_served_the_reply() {
        let second = Endpoint {
            provider_name: "B".to_owned(),
            ..endpoint("b/fp4")
        };
        let third = Endpoint {
            provider_name: "B".to_owned(),
            ..endpoint("b/fp8")
        };
        let tried = [endpoint("a"), second, third];
        let record = generation(
            &tried,
            "vendor/model",
            "harry",
            Some(&finished_by("B")),
            minute(1),
        );
        let expected = Generation {
            tokens: Some(TokenCounts {
                prompt: 1000,
                cached: 800,
                completion: u32::MAX,
            }),
            ..served("b/fp4", 1)
        };
        assert_eq!(record, expected, "the reply is recorded in full");
        let elsewhere = generation(
            &tried,
            "vendor/model",
            "harry",
            Some(&finished_by("C")),
            minute(1),
        );
        assert_eq!(
            elsewhere.provider, None,
            "a provider outside the route has no known slug"
        );
    }

    /// A reply cut off before its closing report is credited to the provider
    /// that was asked first, with no tokens known.
    #[test]
    fn generation_of_a_cut_off_reply_credits_the_first_provider() {
        let tried = [endpoint("a"), endpoint("b")];
        assert_eq!(
            generation(&tried, "vendor/model", "harry", None, minute(1)),
            served("a", 1),
            "the first provider is assumed"
        );
        let unreported = CompletionCall::new(0, Usage::new());
        assert_eq!(
            generation(
                &tried,
                "vendor/model",
                "harry",
                Some(&unreported),
                minute(1)
            ),
            served("a", 1),
            "a report without numbers adds none"
        );
    }
}
