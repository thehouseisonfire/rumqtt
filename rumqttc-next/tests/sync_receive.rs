use std::time::Duration;

use rumqttc::{Client, Connection, MqttOptions, RecvTimeoutError, TryRecvError};

#[test]
fn synchronous_connection_reports_shutdown_through_all_receive_methods() {
    fn assert_connection_traits<T: Send + Unpin + 'static>() {}
    assert_connection_traits::<Connection>();

    let (client, mut connection) =
        Client::builder(MqttOptions::new("facade-test", "localhost")).build();
    client.try_disconnect_now().unwrap();
    assert_eq!(
        connection.try_recv().unwrap_err(),
        TryRecvError::Disconnected
    );
    let error = connection.recv_timeout(Duration::from_secs(1)).unwrap_err();
    assert_eq!(error, RecvTimeoutError::Disconnected);
    assert_eq!(
        error.to_string(),
        "the event loop has finished processing requests"
    );
    assert!(connection.recv().is_err());
    assert!(connection.iter().next().is_none());
    assert!(connection.try_into_parts().is_ok());
}
