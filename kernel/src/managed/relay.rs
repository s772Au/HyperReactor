//! A terminal forward retains its parent lane until the child replies.
use super::*;
use crate::{
    host::{Host, program::Body},
    programs::Cancellation,
    roi::Roi,
    signals::{Poll, Reply},
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    to: String,
    roi: Option<(i32, i32, u32, u32)>,
    args: serde_json::Value,
}

pub(super) struct Guard(Cancellation);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) enum Relay {
    Request(Vec<u8>),
    Waiting(Reply, Guard),
}

fn start(host: &mut Host, parent: &mut Turn, bytes: &[u8], routes: Option<&[(crate::Handle, String, crate::Handle)]>) -> Option<Relay> {
    let request: Request = serde_json::from_slice(bytes).ok()?;
    let to = match routes {
        Some(routes) => routes.iter()
            .find(|(from, name, _)| *from == parent.source() && *name == request.to)?.2,
        None => host.live_handles().into_iter()
            .find(|&h| crate::harness::id(h) == request.to)?,
    };
    let target = host.kernel().config(to)?.target.program.as_ref()?;
    // A managed relay must retain an explicit region. A thread can only
    // consume program pins, never a raw FramePool reference.
    let managed = host.kernel().programs.get(&target.id)?.managed_roi;
    if !managed {
        host.kernel().program_frame(parent)?;
        if !host
            .programs()
            .get(target.id)?
            .entries
            .iter()
            .any(|e| e.name == target.function && matches!(e.body, Body::Thread(_)))
        {
            return None;
        }
    }
    let region = match request.roi {
        Some((x, y, w, h)) => Some(Roi::new(x, y, w, h)?),
        None => None,
    };
    let resource = host.kernel().delegate_received(parent, region)?;
    let now = host.now();
    let (mut child, reply) = host.kernel_mut().call(
        parent,
        to,
        (request.args, resource),
        now,
        |_, _| true,
        || false,
    )?;
    let guard = Guard(Cancellation::default());
    child.cancellation = Some(Cancellation::linked(
        child
            .cancellation
            .take()
            .into_iter()
            .chain([guard.0.clone()]),
    ));
    host.dispatch_turn(child, None, now);
    Some(Relay::Waiting(reply, guard))
}

impl Deployer {
    pub(crate) fn pump_host(&mut self, host: &mut Host) -> Vec<Report> {
        let mut reports = self.pump(host.kernel_mut());
        if !self.roi_relay {
            return reports;
        }
        for (&id, version) in &mut self.versions {
            let mut index = 0;
            while index < version.calls.len() {
                let call = &mut version.calls[index];
                let (Some(turn), Some(relay)) = (call.turn.as_mut(), call.relay.as_mut()) else {
                    index += 1;
                    continue;
                };
                let result = match relay {
                    Relay::Request(bytes) => match start(host, turn, bytes, self.relay_routes.as_deref()) {
                        Some(waiting) => {
                            *relay = waiting;
                            Poll::Pending
                        }
                        None => Poll::Cancelled,
                    },
                    Relay::Waiting(reply, _guard) => reply.poll(host.kernel(), turn),
                };
                if matches!(result, Poll::Pending) {
                    index += 1;
                    continue;
                }
                let mut call = version.calls.remove(index).expect("current call");
                let mut turn = call.turn.take().expect("live parent");
                let kernel = host.kernel_mut();
                if let Poll::Returned(value) = result
                    && kernel.can_execute(&turn)
                    && (!turn.expects_reply() || kernel.reply(&mut turn, value))
                {
                    kernel.finish(turn, Decision::Renew);
                    reports.push(Report::Completed { id, call: call.id });
                } else {
                    kernel.fail(turn);
                    reports.push(Report::CallIsolated {
                        id,
                        call: call.id,
                        reason: IsolateReason::Cancelled,
                    });
                }
                host.wake();
            }
        }
        reports
    }
}
