use std::io;

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

pub(crate) struct Signals {
    arrivals: UnboundedReceiver<i32>,
}

impl Signals {
    pub(crate) fn new(signals: &[i32]) -> io::Result<Self> {
        let (sender, arrivals) = unbounded_channel();
        for &signal in signals {
            listen(signal, &sender)?;
        }
        Ok(Self { arrivals })
    }

    pub(crate) async fn recv(&mut self) -> i32 {
        match self.arrivals.recv().await {
            Some(signal) => signal,
            None => std::future::pending().await,
        }
    }
}

macro_rules! forward {
    ($stream:expr, $signal:expr, $sender:expr) => {{
        let mut stream = $stream;
        let sender: UnboundedSender<i32> = $sender.clone();
        let signal: i32 = $signal;
        tokio::spawn(async move {
            while stream.recv().await.is_some() {
                if sender.send(signal).is_err() {
                    break;
                }
            }
        });
    }};
}

#[cfg(unix)]
fn listen(signal: i32, sender: &UnboundedSender<i32>) -> io::Result<()> {
    use tokio::signal::unix::{signal as unix_signal, SignalKind};
    forward!(unix_signal(SignalKind::from_raw(signal))?, signal, sender);
    Ok(())
}

#[cfg(windows)]
fn listen(signal: i32, sender: &UnboundedSender<i32>) -> io::Result<()> {
    use tokio::signal::windows;
    match signal {
        super::SIGINT => forward!(windows::ctrl_c()?, signal, sender),
        super::SIGHUP => {
            forward!(windows::ctrl_close()?, signal, sender);
            forward!(windows::ctrl_logoff()?, signal, sender);
            forward!(windows::ctrl_shutdown()?, signal, sender);
        }
        _ => {}
    }
    Ok(())
}
