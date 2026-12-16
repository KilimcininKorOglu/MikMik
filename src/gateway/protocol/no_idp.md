> **This deployment runs without an identity provider (`oidc` is not
> configured):** the device sign-in flow described below is unavailable —
> every IdP-backed sign-in route returns 404 and the well-known document
> advertises no OAuth endpoints. Callers authenticate as customer-routed
> inference principals with a short-lived CRI JWT minted by Anthropic (see
> the customer-routed inference section).

