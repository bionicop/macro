use super::*;

#[test]
fn endpoint_encodes_an_address_as_one_segment() {
    let url = endpoint(&["suppression", "bounces", "a+b@x.com"]).unwrap();
    assert_eq!(
        url.as_str(),
        "https://api.sendgrid.com/v3/suppression/bounces/a+b@x.com"
    );
    let url = endpoint(&["suppression", "bounces", "a b?c#d@x.com"]).unwrap();
    assert!(url.as_str().ends_with("/suppression/bounces/a%20b%3Fc%23d@x.com"));
}

#[test]
fn activity_reads_the_message_id_before_the_dot() {
    let message = json!({
        "msg_id": "abc123XYZ.filter0001.1234.5678",
        "status": "delivered",
        "opens_count": 2,
        "clicks_count": 1,
        "last_event_time": "2026-12-08T21:46:38Z",
    });
    let activity = activity_of(&message).unwrap();
    assert_eq!(activity.provider_message_id, "abc123XYZ");
    assert_eq!(activity.status, "delivered");
    assert_eq!((activity.opens, activity.clicks), (2, 1));
    assert!(activity.last_event_at.is_some());
}

#[test]
fn activity_skips_messages_without_an_id() {
    assert!(activity_of(&json!({ "status": "delivered" })).is_none());
    assert!(activity_of(&json!({ "msg_id": ".x" })).is_none());
}
