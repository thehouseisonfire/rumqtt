# rumqttc-next 0.35.1-alpha-1

This prerelease fixes payload corruption when a broker sends a single
MQTT 5 PUBLISH for multiple overlapping subscriptions. Applications now
receive the original payload and all matching Subscription Identifiers.
