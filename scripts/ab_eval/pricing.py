"""Per-token pricing for the Claude and OpenAI models the A/B eval drives, plus a cost estimator.

Rates are USD per million tokens at first-party standard API rates.
Cache writes: 5-minute TTL = 1.25x input, 1-hour TTL = 2x input. Fast mode is a flat multiplier
on every token class and exists only on Claude Opus 5.5 ($8 / $40 per MTok = 2x). Claude Haiku
5.5 prices prompts over 100K tokens at a higher tier. Stdlib only.
"""
from __future__ import annotations
from dataclasses import dataclass


@dataclass(frozen=True)
class ModelPricing:
    """List prices of one model, USD per million tokens."""

    model_id: str
    display_name: str
    input_per_mtok: float
    output_per_mtok: float
    cache_read_per_mtok: float
    cache_write_5m_per_mtok: float
    cache_write_1h_per_mtok: float
    # None: the model has no fast mode (`speed: "fast"` is rejected).
    fast_mode_multiplier: float | None = None
    # Prompts above this many input tokens bill at the long-context rates (None: flat pricing).
    long_context_threshold_tokens: int | None = None
    long_context_input_per_mtok: float | None = None
    long_context_output_per_mtok: float | None = None

    @property
    def supports_fast_mode(self) -> bool:
        return self.fast_mode_multiplier is not None


PRICING: dict[str, ModelPricing] = {
    "claude-opus-5-5": ModelPricing(
        model_id="claude-opus-5-5", display_name="Claude Opus 5.5",
        input_per_mtok=4.00, output_per_mtok=20.00, cache_read_per_mtok=0.20,
        cache_write_5m_per_mtok=5.00, cache_write_1h_per_mtok=8.00,
        fast_mode_multiplier=2.0),
    "claude-sonnet-5-5": ModelPricing(
        model_id="claude-sonnet-5-5", display_name="Claude Sonnet 5.5",
        input_per_mtok=2.00, output_per_mtok=10.00, cache_read_per_mtok=0.10,
        cache_write_5m_per_mtok=2.50, cache_write_1h_per_mtok=4.00),
    # Cache rates derived from the standard multipliers (read 0.1x, write 1.25x / 2x input).
    "claude-haiku-5-5": ModelPricing(
        model_id="claude-haiku-5-5", display_name="Claude Haiku 5.5",
        input_per_mtok=0.10, output_per_mtok=0.50, cache_read_per_mtok=0.01,
        cache_write_5m_per_mtok=0.125, cache_write_1h_per_mtok=0.20,
        long_context_threshold_tokens=100_000, long_context_input_per_mtok=0.50,
        long_context_output_per_mtok=2.50),
}


# Anthropic standard global rates.
# https://platform.claude.com/docs/en/about-claude/pricing
for model_id, name, input_rate, output_rate in (
    ("claude-opus-4", "Claude Opus 4", 15.0, 75.0),
    ("claude-opus-4-1", "Claude Opus 4.1", 15.0, 75.0),
    ("claude-opus-4-5", "Claude Opus 4.5", 5.0, 25.0),
    ("claude-opus-4-6", "Claude Opus 4.6", 5.0, 25.0),
    ("claude-opus-4-7", "Claude Opus 4.7", 5.0, 25.0),
    ("claude-opus-4-8", "Claude Opus 4.8", 5.0, 25.0),
    ("claude-sonnet-4", "Claude Sonnet 4", 3.0, 15.0),
    ("claude-sonnet-4-5", "Claude Sonnet 4.5", 3.0, 15.0),
    ("claude-sonnet-4-6", "Claude Sonnet 4.6", 3.0, 15.0),
    ("claude-haiku-4-5", "Claude Haiku 4.5", 1.0, 5.0),
):
    PRICING[model_id] = ModelPricing(model_id, name, input_rate, output_rate,
                                     input_rate * 0.1, input_rate * 1.25, input_rate * 2)

# https://developers.openai.com/api/docs/pricing
# GPT-6.2's explicit cache-write rates use 30-minute and 12-hour TTLs.
OPENAI_CACHE_WRITE_RATES = {"gpt-6.2-sol": (2.5, 5.0), "gpt-6.2-astra": (10.0, 20.0)}
for model_id, name, input_rate, output_rate, cache_read in (
    ("gpt-5", "GPT-5", 1.25, 10.0, 0.125),
    ("gpt-5-codex", "GPT-5 Codex", 1.25, 10.0, 0.125),
    ("gpt-5.1-codex", "GPT-5.1 Codex", 1.25, 10.0, 0.125),
    ("gpt-5.2", "GPT-5.2", 1.75, 14.0, 0.175),
    ("gpt-5.2-codex", "GPT-5.2 Codex", 1.75, 14.0, 0.175),
    ("gpt-5.3-codex", "GPT-5.3 Codex", 1.75, 14.0, 0.175),
    ("gpt-6.2-sol", "GPT-6.2 Sol", 2.0, 10.0, 0.10),
    ("gpt-6.2-astra", "GPT-6.2 Astra", 8.0, 40.0, 0.40),
):
    writes = OPENAI_CACHE_WRITE_RATES.get(model_id, (input_rate, input_rate))
    PRICING[model_id] = ModelPricing(model_id, name, input_rate, output_rate, cache_read, *writes)


MODEL_ALIASES: dict[str, str] = {
    "opus": "claude-opus-5-5",
    "sonnet": "claude-sonnet-5-5",
    "haiku": "claude-haiku-5-5",
}


def normalize_model(model: str) -> str:
    """Canonical pricing key for `model`: accepts aliases (`opus`), Claude Code context suffixes
    (`claude-opus-5-5[1m]`), Bedrock prefixes (`anthropic.`) and suffixed ids
    (`claude-opus-5-5-fast`). Raises KeyError naming the known models otherwise."""
    name = model.strip().lower()
    if "[" in name:
        name = name.split("[", 1)[0]
    if name.startswith("anthropic."):
        name = name[len("anthropic."):]
    name = MODEL_ALIASES.get(name, name)
    if name in PRICING:
        return name
    for model_id in sorted(PRICING, key=len, reverse=True):
        if name.startswith(model_id + "-"):
            return model_id
    raise KeyError(f"no pricing for model {model!r}; known: {', '.join(sorted(PRICING))}")


def get_pricing(model: str) -> ModelPricing:
    return PRICING[normalize_model(model)]


def fast_mode_models() -> list[str]:
    return sorted(m for m, p in PRICING.items() if p.supports_fast_mode)


def estimate_cost_usd(model: str, input_tokens: int = 0, output_tokens: int = 0,
                      cache_read_tokens: int = 0, cache_creation_tokens: int = 0, *,
                      cache_creation_1h_tokens: int = 0, fast_mode: bool = False,
                      long_context: bool = False) -> float:
    """Estimated USD cost of the given token counts on `model`.

    Token classes follow the Messages API `usage` object: `input_tokens` are uncached input,
    `cache_read_tokens` = `cache_read_input_tokens`, `cache_creation_tokens` =
    `cache_creation_input_tokens` (ALL cache writes), of which `cache_creation_1h_tokens` were
    1-hour-TTL writes (the rest bill at the 5-minute rate). `long_context` applies the model's
    long-context input/output rates when it has them. Raises ValueError on negative counts or
    `fast_mode` for a model without fast mode, KeyError on an unknown model.
    """
    p = get_pricing(model)
    counts = (input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
              cache_creation_1h_tokens)
    if any(n < 0 for n in counts):
        raise ValueError(f"negative token count in {counts}")
    one_hour = min(cache_creation_1h_tokens, cache_creation_tokens)
    five_min = cache_creation_tokens - one_hour
    input_rate, output_rate = p.input_per_mtok, p.output_per_mtok
    if long_context:
        input_rate = p.long_context_input_per_mtok or input_rate
        output_rate = p.long_context_output_per_mtok or output_rate
    cost = (input_tokens * input_rate + output_tokens * output_rate
            + cache_read_tokens * p.cache_read_per_mtok
            + five_min * p.cache_write_5m_per_mtok
            + one_hour * p.cache_write_1h_per_mtok) / 1_000_000
    if fast_mode:
        if p.fast_mode_multiplier is None:
            raise ValueError(f"{p.display_name} has no fast mode "
                             f"(available on: {', '.join(fast_mode_models())})")
        cost *= p.fast_mode_multiplier
    return round(cost, 6)


def estimate_from_usage(model: str, usage: dict[str, object], *, fast_mode: bool = False,
                        long_context: bool = False) -> float:
    """`estimate_cost_usd` over a Messages-API / Claude Code stream-json `usage` dict
    (`input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`,
    optional `cache_creation.ephemeral_1h_input_tokens`, optional `speed: "fast"`)."""

    def count(source: object, key: str) -> int:
        value = source.get(key) if isinstance(source, dict) else None
        return int(value) if isinstance(value, (int, float)) else 0

    return estimate_cost_usd(
        model, count(usage, "input_tokens"), count(usage, "output_tokens"),
        count(usage, "cache_read_input_tokens"), count(usage, "cache_creation_input_tokens"),
        cache_creation_1h_tokens=count(usage.get("cache_creation"),
                                       "ephemeral_1h_input_tokens"),
        fast_mode=fast_mode or usage.get("speed") == "fast", long_context=long_context)
