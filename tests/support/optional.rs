use futures::executor::block_on;
use ikigai_core::{ArgRef, Capability, ContentId, Error, Kernel, Request};

/// Exercise both text decoding and a value the endpoint cannot borrow inline.
#[track_caller]
pub fn refuses_unreadable(kernel: &Kernel, request: Request, field: &str) {
    for (value, why) in [
        (ArgRef::Inline(vec![0xff]), "UTF-8"),
        (ArgRef::Content(ContentId::of(b"body")), "inline"),
    ] {
        let result =
            block_on(kernel.issue(request.clone().with_arg(field, value), &Capability::root()));
        assert!(
            matches!(&result, Err(Error::InvalidArgument { name, detail }) if name == field && detail.contains(why)),
            "{} accepted {field} or gave the wrong refusal for {why}: {:?}",
            request.target,
            result.err()
        );
    }
}
