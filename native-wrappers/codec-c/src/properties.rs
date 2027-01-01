#[allow(
    clippy::wildcard_imports,
    reason = "Shared C ABI types and wire constants"
)]
use super::*;
use v5::PropertyRef;

// Keep the wire identifiers, native variants and C value slots in one table.
// The exhaustive reverse match requires new native variants to be reviewed.
macro_rules! properties {
    ($($id:ident => $variant:ident($slot:ident),)*) => {
        impl TryFrom<PropertyRef<'_>> for MqttProperty {
            type Error = MqttResult;

            fn try_from(property: PropertyRef<'_>) -> Result<Self> {
                Ok(match property {
                    PropertyRef::UserProperty(key, value) => Self {
                        id: MQTTBYTES_USER_PROPERTY,
                        key: key.into(),
                        value: value.into(),
                        ..Self::default()
                    },
                    $(PropertyRef::$variant(value) => Self {
                        id: $id,
                        ..properties!(@output $slot value)
                    },)*
                })
            }
        }

        impl MqttProperty {
            pub(super) unsafe fn read(&self) -> Result<PropertyRef<'_>> {
                use super::encode::{text,short};
                let value = unsafe { short(self.value) }?;
                if self.id == MQTTBYTES_USER_PROPERTY && self.number == 0 {
                    let key = unsafe { short(self.key) }?;
                    return Ok(PropertyRef::UserProperty(text(key)?, text(value)?));
                }
                if self.key.len != 0 {
                    return Err(BAD_PROPERTY);
                }
                Ok(match self.id {
                    $($id => PropertyRef::$variant(properties!(@input $slot self value)),)*
                    _ => return Err(BAD_PROPERTY),
                })
            }
        }
    };
    (@output number $v:ident) => {
        Self {number: u32::try_from($v).map_err(|_| BAD_LENGTH)?, ..Self::default()}
    };
    (@output $slot:ident $v:ident) => {
        Self {value: $v.into(), ..Self::default()}
    };
    (@input number $p:ident $v:ident) => {{
        if !$v.is_empty() { return Err(BAD_PROPERTY); }
        $p.number.try_into().map_err(|_| BAD_PROPERTY)?
    }};
    (@input bytes $p:ident $v:ident) => {{
        if $p.number != 0 { return Err(BAD_PROPERTY); }
        $v
    }};
    (@input text $p:ident $v:ident) => {
        super::encode::text(properties!(@input bytes $p $v))?
    };
}

properties! {
    MQTTBYTES_PAYLOAD_FORMAT_INDICATOR => PayloadFormatIndicator(number),
    MQTTBYTES_MESSAGE_EXPIRY_INTERVAL => MessageExpiryInterval(number),
    MQTTBYTES_CONTENT_TYPE => ContentType(text),
    MQTTBYTES_RESPONSE_TOPIC => ResponseTopic(text),
    MQTTBYTES_CORRELATION_DATA => CorrelationData(bytes),
    MQTTBYTES_SUBSCRIPTION_IDENTIFIER => SubscriptionIdentifier(number),
    MQTTBYTES_SESSION_EXPIRY_INTERVAL => SessionExpiryInterval(number),
    MQTTBYTES_ASSIGNED_CLIENT_IDENTIFIER => AssignedClientIdentifier(text),
    MQTTBYTES_SERVER_KEEP_ALIVE => ServerKeepAlive(number),
    MQTTBYTES_AUTHENTICATION_METHOD => AuthenticationMethod(text),
    MQTTBYTES_AUTHENTICATION_DATA => AuthenticationData(bytes),
    MQTTBYTES_REQUEST_PROBLEM_INFORMATION => RequestProblemInformation(number),
    MQTTBYTES_WILL_DELAY_INTERVAL => WillDelayInterval(number),
    MQTTBYTES_REQUEST_RESPONSE_INFORMATION => RequestResponseInformation(number),
    MQTTBYTES_RESPONSE_INFORMATION => ResponseInformation(text),
    MQTTBYTES_SERVER_REFERENCE => ServerReference(text),
    MQTTBYTES_REASON_STRING => ReasonString(text),
    MQTTBYTES_RECEIVE_MAXIMUM => ReceiveMaximum(number),
    MQTTBYTES_TOPIC_ALIAS_MAXIMUM => TopicAliasMaximum(number),
    MQTTBYTES_TOPIC_ALIAS => TopicAlias(number),
    MQTTBYTES_MAXIMUM_QOS => MaximumQos(number),
    MQTTBYTES_RETAIN_AVAILABLE => RetainAvailable(number),
    MQTTBYTES_MAXIMUM_PACKET_SIZE => MaximumPacketSize(number),
    MQTTBYTES_WILDCARD_SUBSCRIPTION_AVAILABLE => WildcardSubscriptionAvailable(number),
    MQTTBYTES_SUBSCRIPTION_IDENTIFIERS_AVAILABLE => SubscriptionIdentifiersAvailable(number),
    MQTTBYTES_SHARED_SUBSCRIPTION_AVAILABLE => SharedSubscriptionAvailable(number),
}
