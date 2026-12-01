# Models & providers API

Model catalogs, session configuration options, client-managed provider routing, and verified
reasoning effort helpers.

## Models & resolvers (`hrns.server.models`)

::: hrns.server.models
    options:
      members:
        - ModelResolver
        - ProviderModelResolver
        - ModelChoice
        - ResolvedModel
        - SettingOption
        - SettingChoice
        - ModelSetupError
        - merge_settings

## Provider registries (`hrns.server.providers`)

::: hrns.server.providers
    options:
      members:
        - ProviderRegistry
        - InMemoryProviderRegistry
        - ProviderDescriptor
        - ProviderRoute
        - ProviderConfig
        - ProviderDisabled

## Reasoning effort (`hrns.server.reasoning`)

::: hrns.server.reasoning
    options:
      members:
        - native_efforts
        - openai_efforts
