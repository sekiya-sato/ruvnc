//! ファイル転送モード: Ctrl+C / Ctrl+V でファイルを接続先とやり取りする。
//!
//! 接続先で Ctrl+C を押すと、接続先のクリップボードに入ったファイルを手元の一時フォルダーへ
//! 受け取り、手元のクリップボードに入れる。手元でコピーしたファイルをビューアーで Ctrl+V すると、
//! 接続先の一時フォルダーへ送ってから接続先のクリップボードに入れ、接続先へ Ctrl+V を送る。
//! 一時フォルダーは、次に起動したときに消す。

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use ruvnc::transfer::{self, FilePeer, Plan};

/// 接続先で Ctrl+C を押してから、クリップボードにファイルが入るのを待つ時間。
const CLIPBOARD_WAIT: Duration = Duration::from_secs(3);

/// 別のスレッドで行う転送の結果。画面のスレッドで受け取って続きを行う。
pub(super) enum Step {
    /// ファイル転送モードを使えるか確かめた。使えれば、今の接続先のクリップボードの変更番号。
    Checked(io::Result<u32>),
    /// 転送の計画ができた。大きさを確かめてから転送する。
    Planned(Clip),
    /// 接続先のクリップボードにファイルが入らなかった (テキストのコピーなど)。
    Nothing,
    /// メニューからの転送が終わった。結果の説明。
    Summary(String),
    /// 接続先のファイルを受け取った。手元のクリップボードに入れる。
    Received(Vec<PathBuf>),
    /// 接続先のクリップボードにファイルを入れた。接続先へ Ctrl+V を送る。
    /// 入れた後の接続先のクリップボードの変更番号 (自分で入れたファイルを受け取り直さないため)。
    Sent(u32),
    /// 手元のドラッグに渡すファイルを受け取った。
    Dragged,
}

/// コピーまたは貼り付けの転送の計画。
pub(super) struct Clip {
    pub(super) plan: Plan,
    /// 転送先の空き容量。
    pub(super) free: u64,
    stage: Stage,
}

/// 転送先の一時フォルダー。
enum Stage {
    Local(PathBuf),
    Remote(String),
}

/// 接続先がファイル転送モードに対応しているか確かめる。
pub(super) fn check(peer: &FilePeer) -> io::Result<u32> {
    let (sequence, _) = peer.session()?.clipboard_files()?;
    Ok(sequence)
}

/// 接続先で Ctrl+C を押した後、接続先のクリップボードにファイルが入るのを待ち、受け取る計画を立てる。
/// `baseline` は前に調べたときのクリップボードの変更番号。古いコピーを受け取り直さないために使う。
pub(super) fn plan_copy(peer: &FilePeer, baseline: &AtomicU32) -> io::Result<Step> {
    let mut session = peer.session()?;
    let (sequence, items) =
        session.wait_clipboard_files(baseline.load(Ordering::Relaxed), CLIPBOARD_WAIT)?;
    baseline.store(sequence, Ordering::Relaxed);
    if items.is_empty() {
        return Ok(Step::Nothing);
    }
    let stage = transfer::new_stage()?;
    let plan = Plan::receive(&mut session, &items, &stage)?;
    Ok(Step::Planned(Clip {
        plan,
        free: transfer::free_space(&stage),
        stage: Stage::Local(stage),
    }))
}

/// 手元でコピーしたファイルを、接続先の一時フォルダーへ送る計画を立てる。
pub(super) fn plan_paste(peer: &FilePeer, locals: &[PathBuf]) -> io::Result<Step> {
    let mut session = peer.session()?;
    let (stage, free) = session.clipboard_stage()?;
    let plan = Plan::send(&mut session, &stage, locals)?;
    Ok(Step::Planned(Clip {
        plan,
        free,
        stage: Stage::Remote(stage),
    }))
}

/// 接続先でドラッグしているファイルを調べる時間。
const DRAG_WAIT: Duration = Duration::from_millis(500);

/// 接続先でドラッグしているファイルを受け取る。受け取り終わるのを待たずに手元のドラッグを
/// 始められるよう、受け取った後のパスを先に `found` へ知らせる。
/// ドラッグ中は確認を出せないため、確認の要る転送は断る。
pub(super) fn receive_drag(
    peer: &FilePeer,
    found: &std::sync::mpsc::Sender<Vec<PathBuf>>,
    progress: Arc<AtomicU64>,
    total: &AtomicU64,
    cancel: Arc<tokio::sync::Notify>,
    threshold: u64,
) -> io::Result<Step> {
    let mut session = peer.session()?;
    let items = session.dragged_files(DRAG_WAIT)?;
    if items.is_empty() {
        return Ok(Step::Nothing);
    }
    let stage = transfer::new_stage()?;
    let paths = items
        .iter()
        .map(|item| transfer::received_path(&item.path, &stage))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| io::Error::other("受け取れない名前のファイルを含んでいます。"))?;
    let _ = found.send(paths);
    let plan = Plan::receive(&mut session, &items, &stage)?;
    drop(session);
    let size = plan.total_bytes();
    if size > transfer::free_space(&stage) {
        return Err(io::Error::other(
            "手元の一時フォルダーの空き容量が足りません。",
        ));
    }
    if size >= threshold || !plan.blocked.is_empty() {
        return Err(io::Error::other(
            "大きいか、転送できないものを含むため、ドラッグでは受け取りません。接続先で Ctrl+C を押してコピーしてください。",
        ));
    }
    total.store(size, Ordering::Relaxed);
    plan.run_cancellable(peer, false, Some(progress), Some(cancel))?;
    Ok(Step::Dragged)
}

/// 計画どおりに転送し、転送先のクリップボードに入れる準備をする。
pub(super) fn run(peer: &FilePeer, clip: Clip, progress: Arc<AtomicU64>) -> io::Result<Step> {
    // 一時フォルダーは新しく作ったので、同じ名前のファイルはない。
    clip.plan.run_with_progress(peer, false, Some(progress))?;
    match clip.stage {
        Stage::Local(stage) => Ok(Step::Received(transfer::stage_items(&stage)?)),
        Stage::Remote(stage) => Ok(Step::Sent(peer.session()?.set_clipboard(&stage)?)),
    }
}

/// 転送中にタイトルへ添える進み具合。
pub(super) fn progress_label(done: u64, total: u64) -> String {
    if total == 0 {
        return "[転送の準備中]".to_owned();
    }
    let percent = (done.min(total) as f64 * 100.0 / total as f64).floor();
    format!("[転送中 {percent:.0}%]")
}

#[cfg(test)]
mod tests {
    use super::progress_label;

    #[test]
    fn progress_label_shows_percent() {
        assert_eq!(progress_label(0, 0), "[転送の準備中]");
        assert_eq!(progress_label(45, 100), "[転送中 45%]");
        assert_eq!(progress_label(200, 100), "[転送中 100%]");
    }
}
