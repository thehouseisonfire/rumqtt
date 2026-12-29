use rumqttc::{AsyncClient, ClientError, MqttOptions, Request, ValidatedTopicFilter};

#[tokio::test]
async fn malformed_shared_filters_are_rejected_before_unsubscribe_admission() {
    let (sender, receiver) = flume::bounded(1);
    let client = AsyncClient::from_senders(sender);

    for filter in ["$share//sensor", "$share/group/", "$share/gr+oup/sensor"] {
        assert!(ValidatedTopicFilter::new(filter).is_err());
        assert!(matches!(
            client.unsubscribe(filter).await,
            Err(ClientError::InvalidRequest(_))
        ));
        assert!(matches!(
            client.try_unsubscribe_many(["sensor/#", filter]),
            Err(ClientError::InvalidRequest(_))
        ));
        assert!(receiver.is_empty());
    }

    let filter = ValidatedTopicFilter::new("$share/group/sensor/+").unwrap();
    client.unsubscribe(filter).await.unwrap();
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Request::Unsubscribe(unsub) if unsub.filters == ["$share/group/sensor/+"]
    ));
}

#[tokio::test]
async fn malformed_shared_filters_are_rejected_before_tracked_unsubscribe_admission() {
    let (client, _eventloop) =
        AsyncClient::builder(MqttOptions::new("shared-filters", "localhost")).build();
    assert!(matches!(
        client.unsubscribe_tracked("$share//sensor").await,
        Err(ClientError::InvalidRequest(_))
    ));
}

#[test]
fn invalid_raw_subscription_properties_never_reserve_packet_identifiers() {
    use rumqttc::{
        MqttState, QoS, StateError, Subscribe, SubscribeFilter, SubscribeProperties, Unsubscribe,
        UnsubscribeProperties, mqttbytes::Error,
    };

    let mut state = MqttState::builder(10).build();
    let subscribe = Subscribe::new(
        SubscribeFilter::new("sensor/+", QoS::AtLeastOnce),
        Some(SubscribeProperties {
            id: Some(0),
            user_properties: vec![],
        }),
    );
    let unsubscribe = Unsubscribe::new(
        "sensor/+",
        Some(UnsubscribeProperties {
            user_properties: vec![("key".into(), "bad\0value".into())],
        }),
    );

    for (request, expected) in [
        (Request::Subscribe(subscribe), Error::ProtocolError),
        (Request::Unsubscribe(unsubscribe), Error::MalformedPacket),
    ] {
        let error = state.handle_outgoing_packet(request).unwrap_err();
        let StateError::Deserialization(actual) = error else {
            panic!("unexpected state error: {error:?}");
        };
        assert_eq!(
            std::mem::discriminant(&actual),
            std::mem::discriminant(&expected)
        );
        assert!(state.pending_control_requests_is_empty());
        assert_eq!(state.outbound_diagnostics().packet_identifiers_in_use, 0);
    }
    assert!(state.clean().is_empty());
}
