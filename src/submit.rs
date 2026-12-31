//! **エージェントへ送った指示を「必ず 1 ターンとして実行させる」送信手順。**
//!
//! ## なぜ専用のモジュールが要るのか
//!
//! 以前は送信地点ごとに `format!("{text}\r")` を組み立てて PTY へ 1 回で
//! 書いていた (Cockpit の指名送信・一斉送信・かんばん・リモート・失敗切替の
//! 引き継ぎで合計 6 箇所)。これには**エージェントによっては指示が実行されない**
//! という致命的な欠陥がある。
//!
//! Claude Code / Codex / Gemini CLI はいずれも Ink (React for CLI) 製で、
//! stdin を「短時間にまとまって届いたバイト列 = ペースト」として扱う。
//! 本文と確定用の CR が **同じ 1 回の write** で届くと、CR まで込みで
//! ペーストと判定され、**CR が改行として入力欄に入るだけで送信されない**。
//! 症状は「送ったのに、エージェントが入力欄に文字を抱えたまま待機している」。
//! 素のシェルは 1 回の write でも動くため、**エージェントによって効いたり
//! 効かなかったりする**という見え方になっていた。
//!
//! ## 対策 (この順序が全部必要)
//!
//! 1. **本文と確定キーを別々の write に分ける。** 間に [`COMMIT_DELAY`] を置いて
//!    相手が本文を消化し終えてから CR を送る。これが本丸。
//! 2. **相手が承認プロンプトで止まっている間は送らない。** 送ると本文ではなく
//!    「承認への回答」になってしまう (既定が "No, exit" のプロンプトもある)。
//! 3. **bracketed paste が有効なら本文をそれで包む。** 複数行の指示が途中の改行で
//!    分割送信されるのを防ぐ。
//! 4. **入力欄に本文が残っていたら CR を撃ち直す。** 1 と 2 で大半は消えるが、
//!    起動直後の再描画と重なると 1 発目が落ちることがある。ただし撃ち直しは
//!    **承認プロンプトが出ていないときだけ**、入力欄に本文が見えている
//!    あいだ ([`GIVE_UP`] まで)。
//!
//! ## 判断はすべて純粋関数
//!
//! [`decide`] は時刻も PTY も知らない。呼び出し側が集めた [`Peek`] と
//! 経過時間だけで次の一手を返すので、実 PTY 無しでテーブルテストできる。

use std::time::{Duration, Instant};

/// 本文を書いてから確定キー (CR) を送るまでの待ち。
///
/// Ink の貼り付け判定は「直前の chunk から数十 ms 以内」で走る。ここを
/// 短くすると本文と CR が同じペーストへ吸われて**送信されない**。
/// 逆に長くしても体感は変わらない (人間の反応より速い) ので、
/// 安全側に倒して 120ms を採る。
pub const COMMIT_DELAY: Duration = Duration::from_millis(120);

/// 確定キーを送ってから「入力欄が空になったか」を確かめるまでの待ち。
pub const VERIFY_DELAY: Duration = Duration::from_millis(450);

/// 確定キーを送る最大回数 (初回 + 撃ち直し)。
///
/// 無制限に撃つと、相手がたまたま承認プロンプトを出した瞬間に
/// Enter を送り続けて**勝手に承認してしまう**。上限で必ず止める
/// (承認プロンプト中は `attention` で止まるが、上限は最後の砦として残す)。
///
/// **3 回では足りなかった。** 起動に手間取る相手 (MCP を立ち上げている
/// Codex 等) では 3 回とも起動中に当たって終わる — 実機で、同じ Codex でも
/// 起動が速かった側は動き出し、`⚠ MCP startup incomplete` が出ていた側は
/// 本文を入力欄に抱えたまま止まっていた。間隔は回を追うごとに広がるので
/// (`VERIFY_DELAY * 回数`、上限 [`COMMIT_RETRY_MAX`])、12 回で
/// おおよそ 30 秒ぶん粘る。
pub const MAX_COMMIT_TRIES: u8 = 12;

/// 「落ち着くまで待つ」指示 (Issue 着手 / レース / 失敗切替の引き継ぎ) が
/// Idle を待つ上限。これを過ぎたら承認待ちでない限り入れてしまう
/// (スピナーの誤検知で永遠に待たないため)。
pub const READY_WAIT: Duration = Duration::from_secs(45);

/// **理由の無い沈黙**が続いてよい上限。ここを過ぎたら人へ知らせて捨てる。
///
/// **積んでからの総時間ではない。** 総時間で切ると、起動時にモーダルを
/// 出す CLI (フォルダ信頼確認) では**書く前に予算を使い切って諦める**。
/// 実機で Antigravity の担当 2 体が、生ログ 3.5KB (起動表示のみ) のまま
/// 1 文字も受け取れずに終わった — こちらは待っていただけで、相手は
/// ちゃんと確認に答えて入力を待っていた。
///
/// 数えるのは [`holdup`] が「待ってよい理由」を 1 つも見つけられない
/// 時間だけ。承認待ち・起動中・入力欄に本文が残っている、といった
/// **観測できる理由がある間は延びる** (CLAUDE.md「進捗が観測できる限り
/// 待ちを延ばす」)。
pub const GIVE_UP: Duration = Duration::from_secs(120);

/// **人へ返すまでの最後の上限** (理由が観測できていても、ここで諦める)。
///
/// [`GIVE_UP`] を沈黙時間へ移したので、承認プロンプトが永久に閉じない
/// 相手では待ちが無限に延びうる。**待ち続けるのは黙って捨てるのと同じ**
/// なので、ここで必ず人の手へ戻す。
///
/// これは配達の予算ではなく**引き渡しの期限**である (予算のほうは
/// [`GIVE_UP`] が沈黙で測る)。人がモーダルへ答えるまでの時間を十分に
/// 含める必要があるので、分の単位で取る。
pub const GIVE_UP_MAX: Duration = Duration::from_secs(15 * 60);

/// 確定キーを撃つ前に「相手が静かになる」のを待つ上限。
///
/// **忙しい CLI は確定キーを飲み込む** (実機の Codex)。かといって永久に
/// 待つと届かないので、ここを過ぎたら撃って `Verify` で確かめる。
/// `GIVE_UP` より十分短くする — 待ちで予算を使い切ると、撃ち直す機会が
/// 1 度も来ない。
pub const COMMIT_IDLE_WAIT: Duration = Duration::from_secs(20);

/// 確定キーを撃ち直す間隔の上限。
///
/// 回を追うごとに間隔を広げる (`VERIFY_DELAY * 回数`) が、開きすぎると
/// 相手が受け取れるようになってから届くまでが遅くなる。
pub const COMMIT_RETRY_MAX: Duration = Duration::from_secs(3);

/// 送れない状態のときに次を見に行く間隔。
///
/// アイドル時のコストをゼロに保つため、呼び出し側はこの間隔で
/// `request_repaint_after` する (常時再描画はしない)。
pub const POLL: Duration = Duration::from_millis(150);

/// PTY へ送る確定キー。CR (`\r`) — LF ではない。
///
/// 端末の行入力は CR で確定する。`\n` を送るとアプリによっては
/// 「改行の挿入」として扱われ、やはり送信されない。
pub const COMMIT: &[u8] = b"\r";

/// bracketed paste の開始/終了シーケンス。
const PASTE_BEGIN: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// 入力欄の残留判定に使う「本文の末尾」の文字数。
///
/// 先頭ではなく末尾を見るのは、入力欄が狭いと先頭が折り返しで隠れる一方、
/// カーソル手前 (= 末尾) は必ず見えているため。
const TAIL_CHARS: usize = 24;

// ── 本文の整形 ───────────────────────────────────────────────────────

/// PTY へ流してよい形へ整える (純関数)。
///
/// - `\r\n` / `\r` は `\n` へ揃える (CRLF がそのまま行くと二重確定になる)
/// - タブと改行以外の制御文字は落とす (ESC が混ざると端末の状態を壊す)
/// - 末尾の空白と改行は落とす (末尾の改行は「余計な 1 回の確定」になる)
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                // CRLF は 1 個の LF へ畳む
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(ch),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    while out.ends_with([' ', '\t', '\n']) {
        out.pop();
    }
    out
}

/// 本文として PTY へ書くバイト列 (純関数)。
///
/// `bracketed` が真なら bracketed paste で包む — 相手が「これは 1 回の
/// 貼り付けである」と解釈するので、**本文中の改行で分割送信されない**。
/// 偽のときは素の端末へ貼ったのと同じ意味 (改行はその場で行として渡る) に
/// なるが、これは素のシェルでは望ましい挙動なのでそのまま流す。
///
/// 空文字は空のバイト列を返す (呼び出し側が送信そのものを取り止める)。
///
/// 呼び出し側は `let body = sanitize(text)` を一度だけ作り、本文の
/// バイト列はここから、下書き追跡の種など同じ本文を使う他の用途は
/// `body` から取る — 別々に sanitize すると将来ずれる。
pub fn wrap_body(body: &str, bracketed: bool) -> Vec<u8> {
    if body.is_empty() {
        return Vec::new();
    }
    if !bracketed {
        return body.as_bytes().to_vec();
    }
    let mut out = Vec::with_capacity(body.len() + PASTE_BEGIN.len() + PASTE_END.len());
    out.extend_from_slice(PASTE_BEGIN);
    out.extend_from_slice(body.as_bytes());
    out.extend_from_slice(PASTE_END);
    out
}

/// 入力欄の残留判定に使う末尾断片 (純関数)。
///
/// 空白を 1 個へ潰してから末尾 [`TAIL_CHARS`] 文字を取る。入力欄側も同じ
/// 正規化を通してから包含を見るので、折り返しや桁揃えの空白でズレない。
pub fn tail_key(text: &str) -> String {
    let norm = normalize_ws(&sanitize(text));
    let n = norm.chars().count();
    norm.chars().skip(n.saturating_sub(TAIL_CHARS)).collect()
}

/// 空白 (改行・タブ含む) を 1 個の半角空白へ潰す。
fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut sp = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            sp = true;
            continue;
        }
        if sp && !out.is_empty() {
            out.push(' ');
        }
        sp = false;
        out.push(ch);
    }
    out
}

/// 入力欄に本文がまだ残っているか (純関数)。
///
/// `input` は端末画面から拾った「入力欄に見えている文字列」。取れなかった
/// (`None`) ときは **残っていない扱い** にする — 見えないものを根拠に
/// Enter を撃ち直すと、承認プロンプトへ誤爆する危険の方が大きい。
impl Peek {}

pub fn still_pending(input: Option<&str>, tail: &str) -> bool {
    if tail.is_empty() {
        return false;
    }
    match input {
        Some(t) => {
            // **畳まれた貼り付けは「残っている」。**
            //
            // 長い本文を貼ると、入力欄に本文ではなく見出しを出す CLI が
            // ある (`[Pasted Content 2329 chars]`)。本文が消えたように
            // 見えるので、そのまま読むと**送れていないのに「送信済み」**に
            // なる。実機で 6 通中 2 通がこれで落ちた
            // (一覧は `agents::PASTE_PLACEHOLDERS`)。
            if crate::agents::looks_like_pending_paste(t) {
                return true;
            }
            normalize_ws(t).contains(tail)
        }
        None => false,
    }
}

// ── 状態機械 ─────────────────────────────────────────────────────────

/// 送信 1 通の進行段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// 相手が受け取れる状態になるのを待っている (まだ何も書いていない)
    Ready,
    /// 本文を書いた。確定キーを送るのを待っている
    Commit,
    /// 確定キーを送った。効いたかを確かめている
    Verify,
}

/// 相手のいまの様子。呼び出し側が毎フレーム集める。
#[derive(Debug, Clone, Default)]
pub struct Peek {
    /// **この相手はもう入力を受け取れるか。**
    ///
    /// 起動直後の数秒は書いても落ちる CLI がある (Claude Code v2)。
    /// 待つ長さは**カタログが持つ** (`agents::input_ready_ms`) ので、
    /// ここは真偽だけを受け取る — 送信側に CLI ごとの分岐を作らない。
    pub input_ready: bool,
    /// PTY が生きているか
    pub running: bool,
    /// 見張りが Idle と判定しているか
    pub idle: bool,
    /// 承認プロンプト等で止まっているか。**真の間は絶対に送らない**
    pub attention: bool,
    /// アプリが bracketed paste を有効にしているか
    pub bracketed: bool,
    /// 入力欄に見えている文字列 (拾えなければ None)
    pub input: Option<String>,
}

/// **この相手はもう入力を受け取れるか** (純関数)。
///
/// 起動直後の数秒は書いても落ちる CLI がある。それだけでなく、**起動時
/// プロンプト (フォルダ信頼確認) に答えた直後**も同じ — CLI は画面を
/// 作り直すので、その最中に書いた本文は丸ごと捨てられる。実測 (Claude
/// Code v2): 返事の 71ms 後に貼った 6.6KB の指示が消え、担当は 5 分間
/// なにも受け取らないまま「作業中」と出ていた。だから時計は 2 本 —
/// セッション開始からと、最後の自動応答からの**両方**が `ready` を
/// 越えてから書く。待つ長さは 1 つ (カタログの `input_ready_ms`)。
pub fn input_ready(age: Duration, since_reply: Option<Duration>, ready: Duration) -> bool {
    age >= ready && since_reply.is_none_or(|d| d >= ready)
}

/// 送信 1 通。
#[derive(Debug, Clone)]
pub struct Job {
    /// 宛先セッション ID
    pub session: u64,
    /// 送る本文 (整形前)
    pub text: String,
    /// 確定キーまで送るか。偽なら**入力欄へ入れるだけ**で人の Enter を待つ
    pub submit: bool,
    /// Idle になるまで待つか。
    ///
    /// ユーザーが自分で送信ボタンを押した分は **待たない** (偽) —
    /// 押した瞬間に届かないと「効かなかった」と受け取られるため。
    /// 起動直後の自動配達 (Issue 着手・レース・失敗切替) だけが真。
    pub wait_idle: bool,
    /// いまの段
    pub stage: Stage,
    /// 確定キーを送った回数
    pub tries: u8,
    /// 表示用のラベル (トースト)
    pub title: String,
    /// **配達の結果を知りたい呼び出し元の目印** (無ければ `None`)。
    ///
    /// 積めたこと (`queue_submit` が真) と、実際に届いたこと
    /// (`Act::Done`) は**別の時刻に決まる**。積んだ時点で「送った」と
    /// 記録すると、その後に相手が消えても (`Act::Gone`)、入力欄が空かない
    /// まま上限に達しても (`Act::GaveUp`)、呼び出し元は永久に気付けない。
    /// ここに目印を入れておくと、終わり方が呼び出し元へ 1 回だけ返る。
    ///
    /// **送信経路は増やさない。** 目印を運ぶだけで、書き込みはこれまで
    /// どおり `submit_tick` の 1 か所しかない。
    ///
    /// 目印つきの配達はさらに「**同じセッションの因果系列**」でもある
    /// (Team / Coordinator の指示は積まれた順に意味がある)。
    /// [`due_now`] は、同じセッションの先に目印つきの配達が残っている
    /// 間は後の目印つき配達を進めない — 門 (held) で止まっていても同じ。
    /// 目印のない配達 (人の手動送信・API の `user`/`insert`) は独立した
    /// レーンなので、門で止まった目印つきを追い越してよい。
    pub tag: Option<String>,
}

impl Job {
    /// ユーザーが送信操作をした分 (待たない・確定まで送る)。
    pub fn user(session: u64, text: impl Into<String>) -> Self {
        Self {
            session,
            text: text.into(),
            submit: true,
            wait_idle: false,
            stage: Stage::Ready,
            tries: 0,
            title: String::new(),
            tag: None,
        }
    }

    /// 起動直後の自動配達分 (Idle を待つ)。
    pub fn deferred(session: u64, text: impl Into<String>, submit: bool) -> Self {
        Self {
            session,
            text: text.into(),
            submit,
            wait_idle: true,
            stage: Stage::Ready,
            tries: 0,
            title: String::new(),
            tag: None,
        }
    }

    /// 「入力欄へ入れるだけ」の分 (確定キーは送らず、人の Enter を待つ)。
    ///
    /// **これもキューへ積む。** PTY へ生書きすると、先行する確定送信の
    /// 確定キーが届く前に入力欄へ追記され、その確定キーで一緒に
    /// 送信されてしまう (確定までの待ちは最低 [`COMMIT_DELAY`]、
    /// 処理中判定では [`COMMIT_IDLE_WAIT`] まで延びる)。キューへ積めば
    /// [`due_now`] が「入力欄を占有している配達」の間は後続を進めない。
    ///
    /// 書き終わると入力欄は**人の下書き**として占有されたまま残る —
    /// 呼び出し側が `Session::note_input_draft` で印を立て、
    /// この印がある間は後続の `submit=true` が始まらない
    /// (始まると、その確定キーが下書きまで一緒に送信する)。
    /// 解放は人の打鍵 (Enter 等) を `Session::write_typed` が見る。
    pub fn insert(session: u64, text: impl Into<String>) -> Self {
        Self {
            submit: false,
            ..Self::user(session, text)
        }
    }
}

/// [`decide`] が返す次の一手。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// 宛先が消えた / 終了した。黙って捨てる
    Gone,
    /// 本文を PTY へ書く
    WriteBody,
    /// 確定キーを送る
    WriteCommit,
    /// 完了
    Done,
    /// 上限まで待っても届かなかった。ユーザーへ知らせる
    GaveUp,
    /// 安全に配達できない「入れるだけ」— 1 バイトも書かずに断る。
    ///
    /// bracketed paste の無い端末へ改行を含む本文を書くと、途中の改行が
    /// その場で確定として走り、本文の先頭行が**実行**されてしまう。
    /// 「入力欄へ挿入するだけ」の契約を守れないので配達自体を断る
    /// (改行を書き換えて意味を変えることもしない)。
    UnsafeInsert,
    /// まだ。この時間だけ待ってからもう一度見る
    Wait(Duration),
}

/// **待ってよい理由**。観測できているあいだ、沈黙の時計は進まない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holdup {
    /// 承認・フォルダ信頼確認などで止まっている。答えれば必ず先へ進む
    Attention,
    /// まだ起動中で入力を受け取れない (カタログの `input_ready_ms`)
    Starting,
    /// 手を動かしていて確定キーを飲み込む段にいる
    Busy,
    /// 入力欄に本文が見えている = **まだ届いていないという証拠**。
    /// 撃ち直しに意味があるので待ってよい
    Landing,
}

/// いま「待ってよい理由」が観測できるか (**純粋関数**)。
///
/// これが `Some` の間は [`GIVE_UP`] の時計を進めない。**理由が無いまま
/// 静かなときだけ**諦める — 「何も起きていない時間」で切るのであって、
/// 「積んでからの総時間」で切るのではない。
///
/// 相手ごとの分岐はここに書かない (`input_ready` はカタログが決めた真偽を
/// 受け取るだけ)。
pub fn holdup(job: &Job, peek: &Peek) -> Option<Holdup> {
    if !peek.running {
        return None;
    }
    // 承認待ちと起動中は、どの段でも「送れない理由」がはっきりしている。
    if peek.attention {
        return Some(Holdup::Attention);
    }
    if !peek.input_ready {
        return Some(Holdup::Starting);
    }
    match job.stage {
        // 書く前は、上の 2 つ以外に待つ理由が無い (書けるなら書く)。
        Stage::Ready => None,
        // 確定キーを飲み込む相手を待っている間 ([`COMMIT_IDLE_WAIT`] が
        // 段そのものを打ち切るので、ここで無限には延びない)。
        Stage::Commit => (!peek.idle).then_some(Holdup::Busy),
        // 入力欄に本文が残っている = 届いていない証拠。撃ち直しの回数上限
        // ([`MAX_COMMIT_TRIES`]) が別に効くので、ここでも無限には延びない。
        Stage::Verify => {
            still_pending(peek.input.as_deref(), &tail_key(&job.text)).then_some(Holdup::Landing)
        }
    }
}

/// 諦めるべきか (**純粋関数**)。
///
/// * 理由の無い沈黙が [`GIVE_UP`] 続いた → 諦める
/// * 理由が観測できていても [`GIVE_UP_MAX`] を超えた → 人へ返す
fn exhausted(since_quiet: Duration, since_queued: Duration) -> bool {
    since_quiet >= GIVE_UP || since_queued >= GIVE_UP_MAX
}

/// 次の一手を決める (**純粋関数**)。
///
/// * `since_stage` — いまの段に入ってからの経過
/// * `since_quiet` — **待ってよい理由 ([`holdup`]) が最後に見えてから**の経過。
///   諦めの判定はこれで行う (積んでからの総時間ではない)
/// * `since_queued` — 積まれてからの経過 ([`READY_WAIT`] と、人へ返す
///   最後の期限 [`GIVE_UP_MAX`] だけに使う)
///
/// 判断順序が意味を持つ:
/// 1. 生きていなければ何もしない
/// 2. **承認待ちなら絶対に送らない** (本文が承認への回答になってしまう)
/// 3. それから段ごとの進行
pub fn decide(
    job: &Job,
    peek: &Peek,
    since_stage: Duration,
    since_quiet: Duration,
    since_queued: Duration,
) -> Act {
    if !peek.running {
        return Act::Gone;
    }
    match job.stage {
        Stage::Ready => {
            if exhausted(since_quiet, since_queued) {
                return Act::GaveUp;
            }
            // 承認プロンプトで止まっている間は何があっても送らない。
            if peek.attention {
                return Act::Wait(POLL);
            }
            // **まだ受け取れない相手には書かない。**
            //
            // 起動直後に書いても画面に 1 文字も出ない CLI がある。書けた
            // つもりで確定キーまで送ると、配達は「完了」と記録されるのに
            // 相手には何も届かない (実機の Claude Code)。待つ長さは
            // カタログが持つ ([`crate::agents::input_ready_ms`])。
            if !peek.input_ready {
                return Act::Wait(POLL);
            }
            // 「入れるだけ」の本文に改行が残るのに bracketed paste が無い。
            // このまま書けば改行が確定として走り本文の先頭行が実行される —
            // 実行されうるものを「挿入しただけ」と偽れないので配達を断る。
            // (bracketed の能力は配達の時点で見る: 起動直後は `input_ready`
            //  の待ちが先に効くので、能力の交渉前に誤って断らない)
            if !job.submit && !peek.bracketed && sanitize(&job.text).contains('\n') {
                return Act::UnsafeInsert;
            }
            if !job.wait_idle {
                return Act::WriteBody;
            }
            // 自動配達は Idle を待つ。待ちすぎたら入れてしまう
            // (承認待ちでないことは上で確かめてある)。
            if peek.idle || since_queued >= READY_WAIT {
                Act::WriteBody
            } else {
                Act::Wait(POLL)
            }
        }
        Stage::Commit => {
            if !job.submit {
                return Act::Done;
            }
            if since_stage < COMMIT_DELAY {
                return Act::Wait(COMMIT_DELAY - since_stage);
            }
            // **書けたことを確かめてから確定する。**
            //
            // 起動中の CLI は書き込みを丸ごと捨てる。捨てられたことに
            // 気付かずに確定キーを撃つと、`Verify` は「入力欄に本文が
            // 残っていない」を見て**届いた**と判断する — 1 バイトも
            // 送っていないのに配達完了になる。
            //
            // 実機 (Test6) の実測: 6 体のうち **Claude Code 2 体は
            // 指示の痕跡が 0 件**のまま「作業中」と表示され、9 分間
            // 成果物が 1 つも出来なかった。待ち時間を伸ばしても、
            // 環境が変われば同じことが起きる — **確かめるほうが正しい。**
            //
            // 入力欄に本文が見えないなら、書き直す。見えるようになれば
            // 下へ進んで確定する。
            // ── ここにあった「本文が入力欄に見えなければ書き直す」は撤回した ──
            //
            // 入れた動機は正しかった (起動中の CLI が書き込みを捨てるのに、
            // `Verify` は空の入力欄を見て「届いた」と判断していた)。
            // しかし**入力欄の読み取りを証拠として使えなかった**。
            //
            // 一晩の実測で 3 回退行を生み、確認できた利益はゼロだった:
            //
            // | 症状 | 実測 |
            // |---|---|
            // | 上限が無く同じ本文を書き続けた | Codex へ **806 回** |
            // | 起動中を「落ちた」と誤認して諦めた | 書き込み 19 件・配り直しの繰り返し |
            // | 読めない囲みを「落ちた」と誤認した | Codex に**確定キーが 0 回** (本文 9 回) |
            //
            // 最後のものは空を証拠から外しても直らなかった。Codex の入力欄は
            // 空ではなく**こちらの本文でもないもの** (`Ask Codex to do anything` /
            // `[Pasted …]` の囲み) を返すので、「読めていて別の何かがある」
            // という*証拠らしきもの*が常に成立してしまう。
            //
            // 動機のほうは別の手で満たせている:
            // * 起動中に書かない → `agents::input_ready_ms` (`Stage::Ready`)
            // * 承認待ち・処理中に撃たない → `holdup`
            // * 届いていない証拠で撃ち直す → `Stage::Verify` の `still_pending`
            //   (畳まれた貼り付けも `agents::PASTE_PLACEHOLDERS` で拾う)
            //
            // **同じものを足し直さないこと。** 入力欄の読み取りは CLI ごとに
            // 意味が違い、「本文が無い」を安全に言えない。番人は
            // `submit::withdrawn_gate_tests::入力欄の読みを確定の関門にしない`。
            // **相手が手を動かしている間は撃たない。**
            //
            // 忙しい CLI は確定キーを飲み込む。実機の Codex では、本文は
            // 入力欄に入っているのに Enter が効かず、2 通目以降が毎回
            // 止まっていた。1 通目が届いていたのは起動直後で待機していた
            // から — **同じ条件を作ってから撃つ**。
            //
            // 待ちっぱなしにはしない。[`COMMIT_IDLE_WAIT`] を過ぎたら
            // 待たずに撃つ (取りこぼすより、撃って確かめるほうがよい。
            // 効かなければ `Verify` が入力欄を見て撃ち直す)。
            if !peek.idle && since_stage < COMMIT_IDLE_WAIT && !peek.attention {
                return Act::Wait(POLL);
            }
            // 本文を書いてから確定までの間に承認プロンプトが出たら、
            // Enter は承認への回答になる。撃たずに落ち着くのを待つ。
            if peek.attention {
                // **待ち続けない。** ここには上限が無かったので、承認待ちが
                // 続く相手では**本文を入力欄に置いたまま永久に止まって**いた
                // (実機: 指示が入力欄に見えているのに何分経っても送られない)。
                // 送ってしまうと承認への回答になるので、送らずに**人へ返す**。
                //
                // ただし**承認待ちは「観測できる理由」**なので、[`GIVE_UP`]
                // ではなく [`GIVE_UP_MAX`] が期限になる (人がモーダルへ
                // 答えるまでの時間を、こちらの都合で打ち切らない)。
                if exhausted(since_quiet, since_queued) {
                    return Act::GaveUp;
                }
                return Act::Wait(POLL);
            }
            Act::WriteCommit
        }
        Stage::Verify => {
            if since_stage < VERIFY_DELAY {
                return Act::Wait(VERIFY_DELAY - since_stage);
            }
            let stuck = still_pending(peek.input.as_deref(), &tail_key(&job.text));
            // **残っている限り撃ち直す。上限は回数ではなく時間で決める。**
            //
            // 回数で切ると、起動に手間取る相手 (MCP を立ち上げている Codex 等)
            // では**3 回とも起動中に当たって終わる**。実機で、同じ Codex でも
            // 起動が速かった側は動き出し、`⚠ MCP startup incomplete` が出て
            // いた側は本文を入力欄に抱えたまま止まっていた。
            //
            // 入力欄に本文が見えている = まだ届いていない、という**証拠**が
            // あるので、撃ち直しても二重送信にはならない (届けば消える)。
            if !stuck {
                return Act::Done;
            }
            if exhausted(since_quiet, since_queued) || job.tries >= MAX_COMMIT_TRIES {
                // **届かなかったことを黙って完了にしない。** 呼び出し元が
                // 撃ち直せるよう、失敗として返す。
                return Act::GaveUp;
            }
            // 撃ち直しは「承認プロンプトが出ていない」ときだけ
            // (出ていれば Enter は承認への回答になる)。
            if peek.attention {
                return Act::Wait(POLL);
            }
            // **間隔は少しずつ広げる。** 起動中の相手へ 450ms ごとに撃ち続けても
            // 意味が無いので、回を追うごとに待つ (上限 [`COMMIT_RETRY_MAX`])。
            let wait = (VERIFY_DELAY * (1 + u32::from(job.tries))).min(COMMIT_RETRY_MAX);
            if since_stage < wait {
                return Act::Wait(wait - since_stage);
            }
            Act::WriteCommit
        }
    }
}

// ── 待ち行列の 1 通 (時刻つき) ────────────────────────────────────────

/// 1 tick 内で同じ端末の複数送信を進めない。別端末は並行して進める。
#[derive(Default)]
pub struct DeliveryTurn(std::collections::BTreeSet<u64>);

impl DeliveryTurn {
    pub fn enter(&mut self, session: u64) -> bool {
        self.0.insert(session)
    }
}

/// **この tick に動かしてよい配達を、積まれた順に選ぶ** (純関数)。
///
/// PTY の入力欄はセッション内で共有される mutable state なので、壁は
/// キューの位置ではなく**入力欄の占有**で作る:
///
/// * **配達の途中** (本文を書いて、確定・検収が残っている) のジョブは
///   入力欄を占有している。そのセッションの他のジョブは、それが
///   キューを出るまで書き始められない — 確定送信の途中に届いた
///   「入力欄への挿入」が未確定の本文へ追記されて一緒に送信される
///   混線を防ぐ。
/// * **人の下書き** (`insert` が残した本文 = `drafts` にある
///   セッション) が残っている間は、`submit=true` の配達を新しく
///   始めない — 始めると、その確定キーが人の下書きまで一緒に
///   送信する。解放は人の打鍵 (Enter 等) を呼び出し側が検知する。
///   `submit=false` の挿入は下書きへの追記なのでそのまま進めてよい。
/// * **門 (held) が決めるのは `Stage::Ready` な配達の開始可否だけ**。
///   まだ PTY へ 1 バイトも書いていないジョブは占有もこの tick の順番も
///   消費しない — ここで位置を占有させると、門が閉じたままの 1 通に
///   後続の無関係な送信まで永久に連れて行かれる。逆に**書き始めた
///   配達は門が閉じても最後まで運ぶ** — 途中で止めると本文だけが
///   入力欄に残って占有が外れず、門が再び開かない限りそのセッション
///   全体が止まる。追い越しの安全は「後続が書き始めた時点で後続自身が
///   占有者になる (挿入なら下書きになる)」で保つ — 門が開いても、
///   占有が解けるまで先行分は書き始められない。
/// * **ただし目印つき (`job.tag`) の配達同士は同じ因果系列**として
///   扱い、積まれた順にしか進めない。Team / Coordinator の指示は
///   「実装して → テストして」のように意味的に順序が効くので、先行が
///   門で止まっていても後続の目印つきは追い越さない
///   (追い越してよいのは目印のない独立した送信 = 人の手動送信や
///   API 経由の `Job::user` / `Job::insert` だけ)。
/// * 同じ tick に**新しく**書き始めるのはセッションごとに 1 通まで
///   (この判定を通った順に [`DeliveryTurn`] が絞る)。
/// * 別のセッションは従来どおり並行して進む。
///
/// `held`・`queue` は同じ長さで渡すこと。`drafts` は「人の下書きが
/// 残っている可能性がある」セッション ID の集合。
pub fn due_now(
    queue: &[Pending],
    held: &[bool],
    drafts: &std::collections::BTreeSet<u64>,
) -> Vec<bool> {
    debug_assert_eq!(queue.len(), held.len());
    // 入力欄をいま占有している配達 (本文を書き終え、確定・検収の途中) が
    // あるセッション。占有している本人だけが続きを進められる。
    let mut busy = std::collections::BTreeSet::new();
    for p in queue {
        if p.job.stage != Stage::Ready {
            busy.insert(p.job.session);
        }
    }
    let mut turn = DeliveryTurn::default();
    // キュー上、先に目印つきの配達が残っているセッション —
    // 後の目印つき配達は追い越せない (同じ因果系列 = 配達レーン)。
    // 目印のない配達は独立レーンなのでこの判定には入らない。
    let mut tagged_lane: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    queue
        .iter()
        .zip(held.iter().copied())
        .map(|(p, h)| {
            let s = p.job.session;
            // 同じセッションの先の目印つきがキューに残っているか。
            // 門が閉じていようと動いていようと、残っている限り壁になる。
            let waits_for_tagged = p.job.tag.is_some() && tagged_lane.contains(&s);
            if p.job.tag.is_some() {
                tagged_lane.insert(s);
            }
            if p.job.stage != Stage::Ready {
                // 自分が入力欄を占有している配達の続き。
                // **門は開始可否 (`Stage::Ready`) だけを決める** — 一度
                // 本文を書き始めた配達は、門が閉じても途中で止めずに
                // 最後まで運ぶ。ここで止めると本文が入力欄に残ったまま
                // 占有 (`busy`) だけが残り、そのセッションへのあらゆる
                // 配達が永久に止まる (半端な残りは後続の確定キーが
                // 巻き込む材料にもなる)。
                return true;
            }
            if h {
                // 門が閉じている分はこの tick では動かさない。
                // 占有の判定には含めない — まだ PTY へ何も書いていない
                // (`Stage::Ready` しかここへ来ない) ので、止める理由が無い。
                return false;
            }
            if waits_for_tagged {
                // 同じ系列の先の配達が残っている。門で止まっていても順序は守る。
                return false;
            }
            if busy.contains(&s) {
                // 別の配達が入力欄を占有中。それが終わるまで書き始めない。
                return false;
            }
            if p.job.submit && drafts.contains(&s) {
                // insert が残した人の下書きがある。ここで本文と確定キーを
                // 書くと下書きまで一緒に送信されるので、人が解放するまで待つ。
                return false;
            }
            // この tick に新しく書き始めるのはセッションごとに先頭の 1 通。
            turn.enter(s)
        })
        .collect()
}

/// 送信待ちの 1 通。時刻の記帳だけを持ち、判断は [`decide`] に任せる。
#[derive(Debug, Clone)]
pub struct Pending {
    pub job: Job,
    /// 積まれた時刻 (人へ返す最後の期限 [`GIVE_UP_MAX`] に使う)
    queued: Instant,
    /// いまの段に入った時刻
    stage_at: Instant,
    /// **待ってよい理由 ([`holdup`]) が最後に見えた時刻**、または段が
    /// 進んだ時刻。諦めの判定はここからの経過で行う。
    quiet_at: Instant,
}

impl Pending {
    pub fn new(job: Job, now: Instant) -> Self {
        Self {
            job,
            queued: now,
            stage_at: now,
            quiet_at: now,
        }
    }

    /// 次の一手を尋ねる。
    ///
    /// **理由が見えていれば沈黙の時計を打ち直す** — ここが「進捗が
    /// 観測できる限り待ちを延ばす」の実体で、[`decide`] は純粋なまま
    /// 保たれる (時計の管理はこちらの仕事)。
    pub fn act_with_draft(&mut self, peek: &Peek, now: Instant, draft: bool) -> Act {
        // 本文の後に人が入力したら、確定も再試行もせず操作を人に返す。
        // Ready の未着手分は due_now で保留し、insert 自身は完了させる。
        if draft && self.job.submit && self.job.stage != Stage::Ready {
            return Act::GaveUp;
        }
        self.act(peek, now)
    }

    pub fn act(&mut self, peek: &Peek, now: Instant) -> Act {
        if holdup(&self.job, peek).is_some() {
            self.quiet_at = now;
        }
        decide(
            &self.job,
            peek,
            now.saturating_duration_since(self.stage_at),
            now.saturating_duration_since(self.quiet_at),
            now.saturating_duration_since(self.queued),
        )
    }

    /// 段を進める (経過時間の起点も一緒に打ち直す)。
    ///
    /// **同じ段への打ち直し (書き直し) では沈黙の時計を戻さない。**
    /// 戻すと、証拠が 1 つも無いまま本文を書き続ける輪が
    /// [`GIVE_UP`] で止まらなくなる (止まるのは [`GIVE_UP_MAX`] だけになる)。
    pub fn advance(&mut self, stage: Stage, now: Instant) {
        if self.job.stage != stage {
            self.quiet_at = now;
        }
        self.job.stage = stage;
        self.stage_at = now;
    }
}

#[cfg(test)]
mod delivery_turn_tests {
    use super::*;

    #[test]
    fn 同じ端末の本文と確定を混ぜず別端末は進む() {
        let mut queue = vec![
            Job::user(1, "review"),
            Job::user(1, "message"),
            Job::user(2, "other"),
        ];
        for stage in [Stage::Ready, Stage::Commit, Stage::Verify] {
            let mut turn = DeliveryTurn::default();
            for job in &mut queue {
                if turn.enter(job.session) {
                    job.stage = stage;
                }
            }
            assert_eq!(queue[1].stage, Stage::Ready);
            assert_eq!(queue[2].stage, stage);
        }
        queue.remove(0);
        let mut turn = DeliveryTurn::default();
        assert!(turn.enter(queue[0].session));
    }
}

/// **確定送信と「入力欄への挿入」の順序の番人。**
///
/// 挿入を PTY へ生書きしたり、門で止まった先行分へ FIFO の位置を
/// 占有させたりすると、まだ確定していない本文・人の下書きへ追記されて
/// 先行/後続の確定キーで一緒に送信される — これがその回帰テスト。
/// 壁はキュー位置ではなく**入力欄の占有** ([`due_now`] + 呼び出し側の
/// `drafts` 集合) で作る:
/// 配達の途中のジョブだけが入力欄を占有し、insert が残した下書きが
/// ある間は後続の確定送信が始まらない。
#[cfg(test)]
mod ordering_tests {
    use super::*;
    use std::collections::BTreeSet;

    /// `submit_tick` と同じ順序の壁でキューを 1 tick 進める。
    ///
    /// `held` は「配達の外の門が閉じている」印 — 真の分は動かないが、
    /// まだ PTY へ書いていないので占有もしない (後続は追い越せる)。
    /// `drafts` は insert が残した「人の下書き」があるセッション —
    /// insert の本文が書かれた時点で入り、人の打鍵 (このテスト群では
    /// 明示的に `clear` する) で解かれるまで `submit=true` を止める。
    /// `input` は擬似的な入力欄 (本文が書かれると残り、確定キーが効くと
    /// 空になる)。PTY へ書かれたものと配達の完了を `log` へ起きた順に
    /// 記録する。時刻は論理時刻 (実時間を待たない)。
    fn step(
        queue: &mut Vec<Pending>,
        held: &[bool],
        drafts: &mut BTreeSet<u64>,
        input: &mut String,
        log: &mut Vec<String>,
        t: Instant,
    ) {
        let peek = Peek {
            running: true,
            input_ready: true,
            idle: true,
            input: Some(input.clone()),
            ..Default::default()
        };
        let mut due = due_now(queue, held, drafts).into_iter();
        queue.retain_mut(|p| {
            if !due.next().unwrap_or(false) {
                return true; // 順番待ち (この tick では動かない)
            }
            match p.act_with_draft(&peek, t, drafts.contains(&p.job.session)) {
                Act::WriteBody => {
                    log.push(format!("本文:{}", p.job.text));
                    *input = p.job.text.clone();
                    // insert は書き終えても入力欄に残る = 人の下書き。
                    if !p.job.submit {
                        drafts.insert(p.job.session);
                    }
                    p.advance(Stage::Commit, t);
                    true
                }
                Act::WriteCommit => {
                    log.push(format!("確定:{}", p.job.text));
                    input.clear();
                    p.advance(Stage::Verify, t);
                    true
                }
                Act::Done => {
                    log.push(format!("完了:{}", p.job.text));
                    false
                }
                Act::UnsafeInsert => {
                    // 安全に入れられない「入れるだけ」は書かずに断る。
                    log.push(format!("拒否:{}", p.job.text));
                    false
                }
                Act::Gone | Act::GaveUp => false,
                Act::Wait(_) => true,
            }
        });
    }

    #[test]
    fn 手入力が割り込んだら確定も再送もせず下書きを守る() {
        for stage in [Stage::Commit, Stage::Verify] {
            let now = Instant::now();
            let mut p = Pending::new(Job::user(1, "A"), now);
            p.advance(stage, now);
            let mut queue = vec![p, Pending::new(Job::user(1, "C"), now)];
            let mut drafts = BTreeSet::from([1]);
            let mut input = String::from("AB");
            let mut log = Vec::new();
            step(
                &mut queue,
                &[false, false],
                &mut drafts,
                &mut input,
                &mut log,
                now + COMMIT_DELAY,
            );
            assert!(log.is_empty());
            assert_eq!(input, "AB");
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].job.text, "C");
            assert!(drafts.contains(&1));
        }
    }

    /// **「A を確定送信 → A の確定前に B を入力欄へ挿入」で
    /// B の本文は A が終わるまで書かれず、確定キーも B へは行かない。**
    #[test]
    fn 確定前に届いた挿入は先行する配達が終わってから書かれる() {
        let t0 = Instant::now();
        let mut queue = vec![
            Pending::new(Job::user(1, "本文A"), t0),
            Pending::new(Job::insert(1, "本文B"), t0),
        ];
        let mut input = String::new();
        let mut log: Vec<String> = Vec::new();
        let mut drafts = BTreeSet::new();
        let mut t = t0;
        for _ in 0..100 {
            if queue.is_empty() {
                break;
            }
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            [
                "本文:本文A",
                "確定:本文A",
                "完了:本文A",
                "本文:本文B",
                "完了:本文B",
            ],
            "確定送信の途中へ挿入の本文が紛れ込んだ (B が A の確定キーで送信される)"
        );
        // B には確定キーが行っていない (本文が入力欄に残っている)。
        assert!(!log.iter().any(|l| l == "確定:本文B"));
    }

    /// **挿入のあとの確定送信は、人の下書きが解放されるまで始まらない。**
    ///
    /// insert B → submit C の順で積まれたとき、B の本文が残ったまま C が
    /// 本文+確定キーを書くと、B まで一緒に送信される — 「入れるだけ」の
    /// 仕様違反。人が Enter 等で解放するまで C は本文も確定キーも書けない。
    #[test]
    fn 挿入のあとの確定送信は下書きが解放されるまで待つ() {
        let t0 = Instant::now();
        let mut queue = vec![
            Pending::new(Job::insert(1, "本文B"), t0),
            Pending::new(Job::user(1, "本文C"), t0),
        ];
        let mut input = String::new();
        let mut log: Vec<String> = Vec::new();
        let mut drafts = BTreeSet::new();
        let mut t = t0;
        // B が入力欄へ入ったあと、C は下書きが残っている間は何も書かない。
        for _ in 0..10 {
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            ["本文:本文B", "完了:本文B"],
            "下書きが残っているのに後続の確定送信を書き始めた"
        );
        assert!(!queue.is_empty(), "C が消えてしまった (届いていないのに)");
        // 人が Enter で確定 (または消去) した = 下書きの占有が解けた。
        drafts.clear();
        for _ in 0..100 {
            if queue.is_empty() {
                break;
            }
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            [
                "本文:本文B",
                "完了:本文B",
                "本文:本文C",
                "確定:本文C",
                "完了:本文C",
            ],
            "解放前に C が進んだ、または B が確定キーで送信された"
        );
    }

    /// **門で止まっている先行分はまだ PTY を触っていないので、
    /// 独立した後続を止めない。**
    ///
    /// 門 (承認待ち等) が閉じたままの配達に FIFO の位置を占有させると、
    /// 後続の無関係な送信が永久に進めない。追い越しの安全は占有で保つ:
    /// 後続 (B) が書き始めた時点で B 自身が占有者になる (挿入なら
    /// 下書きとして残る) ので、門が開いても A は占有が解けるまで
    /// 書き始められない — A の確定キーが B の下書きを巻き込まない。
    /// (実際に門で止まるのは目印つきの配達なので、A には目印を付ける)
    #[test]
    fn 門で止まっている先行分は後続を止めないが下書きは守られる() {
        let t0 = Instant::now();
        let mut a = Job::user(1, "本文A");
        a.tag = Some("run|instr:1".into());
        let mut queue = vec![
            Pending::new(a, t0),
            Pending::new(Job::insert(1, "本文B"), t0),
        ];
        let mut input = String::new();
        let mut log: Vec<String> = Vec::new();
        let mut drafts = BTreeSet::new();
        let mut t = t0;
        // A の門が閉じている間、B (insert) は進める = 永久ブロックしない。
        for _ in 0..5 {
            t += POLL;
            let held: Vec<bool> = queue.iter().map(|p| p.job.text == "本文A").collect();
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            ["本文:本文B", "完了:本文B"],
            "門で止まっている先行分に後続が永久ブロックされている: {log:?}"
        );
        // 門が開いても、B の下書きが残っている間は A は始まらない
        // (ここが混線を防ぐ壁: A の確定キーが B を巻き込まない)。
        for _ in 0..5 {
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            ["本文:本文B", "完了:本文B"],
            "人の下書きが残っているのに確定送信を書き始めた: {log:?}"
        );
        // 人が解放すると A は普通に届く。
        drafts.clear();
        for _ in 0..100 {
            if queue.is_empty() {
                break;
            }
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            [
                "本文:本文B",
                "完了:本文B",
                "本文:本文A",
                "確定:本文A",
                "完了:本文A",
            ],
            "門で止まった先行分が届かなかった / 下書きを巻き込んだ: {log:?}"
        );
        // B には一度も確定キーが行っていない。
        assert!(!log.iter().any(|l| l == "確定:本文B"));
    }

    /// **配達の途中 (本文を書いて確定待ち) へ挿入は割り込まない。**
    ///
    /// 占有しているのは「キュー上の先頭」ではなく「入力欄を持っている
    /// 配達」。確定待ちの途中で届いた挿入は、その配達がキューを出てから
    /// 書かれる。
    #[test]
    fn 配達の途中へ挿入は割り込まない() {
        let t0 = Instant::now();
        let mut a = Pending::new(Job::user(1, "本文A"), t0);
        // 本文を書き終え、確定を待っている状態から始める。
        a.advance(Stage::Commit, t0);
        let queue = vec![a, Pending::new(Job::insert(1, "本文B"), t0)];
        // A は配達の途中なので進み、B は同じセッションなので待つ。
        // 別セッションの C は従来どおり並行して進める。
        let mut queue = queue;
        queue.push(Pending::new(Job::user(2, "別端末"), t0));
        let drafts = BTreeSet::new();
        let due = due_now(&queue, &[false, false, false], &drafts);
        assert_eq!(due, vec![true, false, true]);
    }

    /// **門で止まっている先行分は、独立した後続を永久に止めない**
    /// (純関数レベル)。
    ///
    /// A が門で止まっていても、まだ PTY へ書いていないので
    /// 同じセッションの独立した後続 C (目印なし) は進められる。
    /// 別セッション D も並行。ただし同じ因果系列の後続 B (目印つき)
    /// は追い越せない — 系列の壁がないと B がこの tick の 1 通を取り、
    /// C まで止まってしまうので、系列の壁そのものを検証する。
    /// (追い越しの安全は [`門で止まっている先行分は後続を止めないが下書きは守られる`]
    ///  が挙動で保証する)
    #[test]
    fn 門で止まった先行分は独立した後続を止めない() {
        let t0 = Instant::now();
        let mut a = Job::user(1, "門で止まっている命令");
        a.tag = Some("run|instr:1".into());
        let mut b = Job::user(1, "同じ系列の後続");
        b.tag = Some("run|instr:2".into());
        let queue = vec![
            Pending::new(a, t0),
            Pending::new(b, t0),
            Pending::new(Job::user(1, "人の独立した送信"), t0),
            Pending::new(Job::user(2, "別端末"), t0),
        ];
        let drafts = BTreeSet::new();
        // A が門で止まっていても: 独立レーンの C と別セッション D は進む。
        // 同じ系列の B だけは追い越さない (順序のある指示なので)。
        let due = due_now(&queue, &[true, false, false, false], &drafts);
        assert_eq!(due, vec![false, false, true, true]);
        // A の門が開いたら A が先 — 同じ系列の B と、同じ tick の
        // 新規 1 通の壁で C はこの tick では待つ
        let due = due_now(&queue, &[false, false, false, false], &drafts);
        assert_eq!(due, vec![true, false, false, true]);
    }

    /// **門で止まった目印つきの命令を、同じ系列の後続は絶対に追い越さない。**
    ///
    /// Team / Coordinator の指示 (例: 「実装して」→「テストして」) は
    /// 順序に意味がある。先行 A が門で止まっている間に後続 B が書き始めると
    /// 逆順で届いてしまうので、キューに A が残っている限り B は進まない。
    /// 独立した挿入 C (目印なし) は進んでよいが、それが残す人の下書きは
    /// 門が開いたあとの A をも止める (A の確定キーが C を巻き込まない)。
    #[test]
    fn 門で止まった命令を同じ系列の後続が追い越さない() {
        let t0 = Instant::now();
        let mut a = Job::user(1, "命令A");
        a.tag = Some("run|instr:1".into());
        let mut b = Job::user(1, "命令B");
        b.tag = Some("run|instr:2".into());
        let mut queue = vec![
            Pending::new(a, t0),
            Pending::new(b, t0),
            Pending::new(Job::insert(1, "追記C"), t0),
        ];
        let mut input = String::new();
        let mut log: Vec<String> = Vec::new();
        let mut drafts = BTreeSet::new();
        let mut t = t0;
        // A の門が閉じている間: 同じ系列の B は何も書かない (追い越さない)。
        // 独立した挿入 C だけが進み、人の下書きを残す。
        for _ in 0..5 {
            t += POLL;
            let held: Vec<bool> = queue.iter().map(|p| p.job.text == "命令A").collect();
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            ["本文:追記C", "完了:追記C"],
            "門で止まった命令を同じ系列の後続が追い越した: {log:?}"
        );
        // 門が開いても、C の下書きが残っている間は A も B も書き始めない。
        for _ in 0..5 {
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            ["本文:追記C", "完了:追記C"],
            "人の下書きが残っているのに命令を書き始めた: {log:?}"
        );
        // 人が解放すると、命令は積まれた順 (A → B) にだけ届く。
        drafts.clear();
        for _ in 0..100 {
            if queue.is_empty() {
                break;
            }
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            [
                "本文:追記C",
                "完了:追記C",
                "本文:命令A",
                "確定:命令A",
                "完了:命令A",
                "本文:命令B",
                "確定:命令B",
                "完了:命令B",
            ],
            "命令の順序が壊れた / 下書きを確定キーで巻き込んだ: {log:?}"
        );
        assert!(!log.iter().any(|l| l == "確定:追記C"));
    }

    /// **人の下書きは確定送信だけを止め、挿入 (追記) は止めない。**
    ///
    /// 下書きに挿入を追記しても確定キーは飛ばないので混線は起きない。
    /// 止めるのは `submit=true` だけ — 止めないと後続の確定キーが
    /// 下書きごと送信する。
    #[test]
    fn 下書きは確定送信だけを止める() {
        let t0 = Instant::now();
        let mut drafts = BTreeSet::new();
        drafts.insert(1_u64);
        let queue = vec![
            Pending::new(Job::user(1, "確定送信"), t0),
            Pending::new(Job::insert(1, "追記"), t0),
            Pending::new(Job::user(2, "別端末"), t0),
        ];
        let due = due_now(&queue, &[false, false, false], &drafts);
        assert_eq!(due, vec![false, true, true]);
    }

    /// **長文の挿入が残す下書きは、消し切るまで後続の確定送信を止める。**
    ///
    /// 解放判定には実物の追跡器 ([`crate::terminal::InputDraft`]) を使う —
    /// 追跡は文字数の積算で上限が無いので、本文が `PROMPT_KEEP_CHARS`
    /// を超えても途中の Backspace で「空」と誤判定しない。
    /// (`drafts` 集合は `Session::input_draft` が返す占有印に相当)
    #[test]
    fn 長文の挿入の下書きは消し切るまで後続の確定送信を止める() {
        let t0 = Instant::now();
        let long = "あ".repeat(crate::terminal::PROMPT_KEEP_CHARS + 1000);
        let mut queue = vec![
            Pending::new(Job::insert(1, long.clone()), t0),
            Pending::new(Job::user(1, "後続"), t0),
        ];
        let mut input = String::new();
        let mut log: Vec<String> = Vec::new();
        let mut drafts = BTreeSet::new();
        // 解放判定は実物の追跡器 — Backspace で残量が尽きるまで解かない。
        let mut draft = crate::terminal::InputDraft::seeded(&long);
        let mut t = t0;
        // 挿入だけが書かれて人の下書きが残る (後続の確定送信は始まらない)。
        for _ in 0..5 {
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            [format!("本文:{long}"), format!("完了:{long}")],
            "挿入が書かれていない / 下書きがあるのに後続が動いた: {log:?}"
        );
        assert!(drafts.contains(&1));
        // 残り 1 文字になるまで消しても解放されない → 後続は動かない。
        for _ in 0..crate::terminal::PROMPT_KEEP_CHARS + 999 {
            assert!(!draft.feed(b"\x7f"), "追跡が打ち切られて早期解放した");
        }
        for _ in 0..5 {
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(log.len(), 2, "下書きが残っているのに後続が動いた: {log:?}");
        // 最後の 1 文字を消す = 人が下書きを捨てた → 解放、後続が進む。
        assert!(draft.feed(b"\x7f"));
        drafts.clear();
        for _ in 0..100 {
            if queue.is_empty() {
                break;
            }
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            &log[2..],
            ["本文:後続", "確定:後続", "完了:後続"],
            "解放後に後続が届かなかった: {log:?}"
        );
    }

    /// **挿入だけなら本文を 1 度だけ書き、確定キーは送らない。**
    #[test]
    fn 挿入は本文を一度だけ書いて確定キーを送らない() {
        let t0 = Instant::now();
        let mut queue = vec![Pending::new(Job::insert(1, "本文B"), t0)];
        let mut input = String::new();
        let mut log: Vec<String> = Vec::new();
        let mut drafts = BTreeSet::new();
        let mut t = t0;
        for _ in 0..100 {
            if queue.is_empty() {
                break;
            }
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            ["本文:本文B", "完了:本文B"],
            "挿入が複数回書かれた / 確定キーが飛んだ"
        );
        // 書き終わったあとも下書きとして占有が残る。
        assert!(drafts.contains(&1));
    }

    /// **配達の途中で門が閉じても、始めた配達は最後まで運んで占有を返す。**
    ///
    /// 門 (Team の Pause / Stop) が止めるのは `Stage::Ready` の開始だけ。
    /// `Commit` / `Verify` まで来た配達を門で止めると、本文だけが入力欄に
    /// 残ったまま占有が外れず、門が再び開かない限りそのセッションへの
    /// 後続すべて (人の手動送信を含む) が永久に止まる — 占有リーク。
    /// なので書き始めた分は門にかかわらず運び終え、キューと占有の両方を
    /// 解放してから独立した後続へ進む。
    #[test]
    fn 配達の途中で門が閉じても占有は最後まで運ばれて返る() {
        let t0 = Instant::now();
        let mut a = Job::user(1, "命令A");
        a.tag = Some("run|instr:1".into());
        let mut queue = vec![
            Pending::new(a, t0),
            // 独立した同じセッションの送信 — A が永久 held 化しても
            // 置き去りにされてはいけない。
            Pending::new(Job::user(1, "人の独立した送信"), t0),
        ];
        let mut input = String::new();
        let mut log: Vec<String> = Vec::new();
        let mut drafts = BTreeSet::new();
        let mut t = t0;
        // 門が開いているうちに A が書き始める (Stage::Commit へ進む)。
        t += POLL;
        step(
            &mut queue,
            &[false, false],
            &mut drafts,
            &mut input,
            &mut log,
            t,
        );
        assert_eq!(log, ["本文:命令A"], "A が書き始めていない: {log:?}");
        // ここで Team Pause / Stop で A の門が閉じる。以後 held=true のまま。
        for _ in 0..200 {
            if queue.is_empty() {
                break;
            }
            t += POLL;
            let held: Vec<bool> = queue.iter().map(|p| p.job.text == "命令A").collect();
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert!(
            queue.is_empty(),
            "門が閉じたままの配達が占有を抱えて残った: {queue:?}"
        );
        assert_eq!(
            log,
            [
                "本文:命令A",
                "確定:命令A",
                "完了:命令A",
                "本文:人の独立した送信",
                "確定:人の独立した送信",
                "完了:人の独立した送信",
            ],
            "始まった配達が門で止まった / 独立した後続が置き去りになった: {log:?}"
        );
    }

    /// **まだ書き始めていない分は、門が閉じている間は始めない。**
    /// (案A の逆側 — 門が効くのは Ready の開始だけだが、効く場面では
    ///  ちゃんと効くことを固定する)
    #[test]
    fn 書き始める前の配達は門が閉じている間は待つ() {
        let t0 = Instant::now();
        let mut a = Job::user(1, "命令A");
        a.tag = Some("run|instr:1".into());
        let mut queue = vec![Pending::new(a, t0)];
        let mut input = String::new();
        let mut log: Vec<String> = Vec::new();
        let mut drafts = BTreeSet::new();
        let mut t = t0;
        for _ in 0..10 {
            t += POLL;
            step(&mut queue, &[true], &mut drafts, &mut input, &mut log, t);
        }
        assert!(log.is_empty(), "門が閉じているのに書き始めた: {log:?}");
        // Resume で門が開くと普通に届く。
        for _ in 0..100 {
            if queue.is_empty() {
                break;
            }
            t += POLL;
            step(&mut queue, &[false], &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            ["本文:命令A", "確定:命令A", "完了:命令A"],
            "Resume 後に届かなかった: {log:?}"
        );
    }

    /// **bracketed paste の無い端末へは、複数行の「入れるだけ」を書かずに断る。**
    ///
    /// 包めない本文中の改行は確定として走る — 先頭行が実行され、追跡上は
    /// 全部残っていることになり divergence する。内容を書き換えて意味を
    /// 変えることもしないので、1 バイトも書かずに拒否して先へ進む。
    #[test]
    fn bracketedの無い端末へは複数行の挿入を書かずに断る() {
        let t0 = Instant::now();
        let mut queue = vec![
            Pending::new(Job::insert(1, "一行目\n二行目"), t0),
            Pending::new(Job::user(1, "後続"), t0),
        ];
        let mut input = String::new();
        let mut log: Vec<String> = Vec::new();
        let mut drafts = BTreeSet::new();
        let mut t = t0;
        for _ in 0..100 {
            if queue.is_empty() {
                break;
            }
            t += POLL;
            let held = vec![false; queue.len()];
            step(&mut queue, &held, &mut drafts, &mut input, &mut log, t);
        }
        assert_eq!(
            log,
            ["拒否:一行目\n二行目", "本文:後続", "確定:後続", "完了:後続"],
            "拒否されなかった / 断った分がキューを詰まらせた: {log:?}"
        );
        // 1 バイトも入力欄へ残らない・占有も残らない。
        assert!(!input.contains("一行目"), "拒否した本文を書いた: {input:?}");
        assert!(!drafts.contains(&1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peek_ready() -> Peek {
        Peek {
            input_ready: true,
            running: true,
            idle: true,
            attention: false,
            bracketed: true,
            input: None,
        }
    }

    /// **待ってよい理由が 1 つも無いまま** `since` だけ経った、と読む。
    ///
    /// [`holdup`] が `None` の状況では沈黙の時計と総経過が一致するので、
    /// この形が `Pending::act` の実際の呼び方と同じになる。理由がある
    /// 状況 (承認待ち・起動中・入力欄に残留) は、時計が別々に進むので
    /// [`decide`] を直接呼んで書き分ける。
    fn decide_quiet(job: &Job, peek: &Peek, since_stage: Duration, since: Duration) -> Act {
        decide(job, peek, since_stage, since, since)
    }

    /// **自動応答の直後は、セッションが古くても「まだ」。**
    #[test]
    fn 自動応答の直後は受け取れない() {
        let ready = Duration::from_millis(3_000);
        // 起動直後 = まだ。
        assert!(!input_ready(Duration::from_millis(500), None, ready));
        // 起動から十分 = 受け取れる。
        assert!(input_ready(Duration::from_secs(10), None, ready));
        // 起動から十分でも、信頼確認に答えた 71ms 後 = まだ (実測の穴)。
        assert!(!input_ready(
            Duration::from_secs(10),
            Some(Duration::from_millis(71)),
            ready
        ));
        // 答えてから十分 = 受け取れる。
        assert!(input_ready(
            Duration::from_secs(10),
            Some(Duration::from_secs(4)),
            ready
        ));
        // 待ち時間を持たない CLI (ready = 0) はいつでも受け取れる。
        assert!(input_ready(
            Duration::ZERO,
            Some(Duration::ZERO),
            Duration::ZERO
        ));
    }

    #[test]
    fn 改行コードは_lf_へ揃えて末尾の空白を落とす() {
        assert_eq!(sanitize("a\r\nb\r\n"), "a\nb");
        assert_eq!(sanitize("a\rb"), "a\nb");
        assert_eq!(sanitize("  a  \n\n"), "  a");
    }

    #[test]
    fn 制御文字は落とすがタブと改行は残す() {
        assert_eq!(sanitize("a\x07b\tc\nd"), "ab\tc\nd");
        assert!(!sanitize("\x1b[31mred").contains('\x1b'));
    }

    /// **本文と確定キーは絶対に 1 回の write にしない** — これを混ぜると
    /// Ink 系 TUI がまとめてペーストと判定し、CR が改行として飲まれる。
    #[test]
    fn 本文のバイト列に確定キーを含めない() {
        for bracketed in [false, true] {
            let b = wrap_body(&sanitize("やること"), bracketed);
            assert!(!b.ends_with(COMMIT), "bracketed={bracketed}");
            assert!(!b.contains(&b'\r'), "bracketed={bracketed}");
        }
    }

    #[test]
    fn bracketed_なら本文を包む() {
        let b = wrap_body(&sanitize("一行目\n二行目"), true);
        let s = String::from_utf8(b).unwrap();
        assert_eq!(s, "\x1b[200~一行目\n二行目\x1b[201~");
    }

    #[test]
    fn bracketed_でなければ素のまま送る() {
        let b = wrap_body(&sanitize("ls -la"), false);
        assert_eq!(String::from_utf8(b).unwrap(), "ls -la");
    }

    #[test]
    fn 空文字は空のバイト列() {
        assert!(wrap_body(&sanitize("   \n "), true).is_empty());
    }

    /// 承認プロンプトが出ている間は、どの段でも絶対に書かない。
    /// (本文が「承認への回答」になると、既定が "No, exit" の
    ///  プロンプトではセッションごと終了する)
    #[test]
    fn 承認待ちの間は何も送らない() {
        let peek = Peek {
            attention: true,
            ..peek_ready()
        };
        for stage in [Stage::Ready, Stage::Commit] {
            let job = Job {
                stage,
                ..Job::user(1, "やって")
            };
            assert!(
                matches!(
                    decide_quiet(&job, &peek, Duration::from_secs(5), Duration::from_secs(5)),
                    Act::Wait(_)
                ),
                "stage={stage:?} で送ろうとした"
            );
        }
    }

    /// ユーザーが押した送信は Idle を待たない (待つと「効かない」に見える)。
    #[test]
    fn ユーザー送信は_idle_を待たずに書く() {
        let peek = Peek {
            idle: false,
            ..peek_ready()
        };
        let job = Job::user(1, "やって");
        assert_eq!(
            decide_quiet(&job, &peek, Duration::ZERO, Duration::ZERO),
            Act::WriteBody
        );
    }

    /// **bracketed paste の無い端末へは、複数行の「入れるだけ」を書かずに断る。**
    ///
    /// 包めない本文中の改行は確定キーとして走る — 先頭行が実行されて
    /// 「挿入するだけ」の契約を破る。改行を消したり書き換えたりして
    /// 意味を変えることもしないので、配達時点で 1 バイトも書かずに拒否する。
    /// (キュー投入時点ではなく配達時点の判定: 端末が bracketed を返すのは
    ///  起動交渉のあとなので、積む時点では capability がまだ分からない)
    #[test]
    fn bracketedの無い端末へ複数行を挿入する指示は危険なので断る() {
        let plain = Peek {
            bracketed: false,
            ..peek_ready()
        };
        let job = Job::insert(1, "echo 1\necho 2");
        // 複数行 + 包めない端末 → 断る。
        assert_eq!(
            decide_quiet(&job, &plain, Duration::ZERO, Duration::ZERO),
            Act::UnsafeInsert
        );
        // 同じ複数行でも `submit=true` (確定送信) なら従来どおり送る —
        // 実行してよいのは確定送信だけで、確定キーはキューが付け足す。
        assert_eq!(
            decide_quiet(
                &Job::user(1, "echo 1\necho 2"),
                &plain,
                Duration::ZERO,
                Duration::ZERO
            ),
            Act::WriteBody
        );
        // 単一行の挿入は従来どおり書ける。
        assert_eq!(
            decide_quiet(
                &Job::insert(1, "echo 1"),
                &plain,
                Duration::ZERO,
                Duration::ZERO
            ),
            Act::WriteBody
        );
        // bracketed のある端末では複数行も包んで安全に挿入できる。
        assert_eq!(
            decide_quiet(&job, &peek_ready(), Duration::ZERO, Duration::ZERO),
            Act::WriteBody
        );
    }

    /// 自動配達は Idle を待つが、待ちすぎたら入れる。
    #[test]
    fn 自動配達は_idle_を待ち上限で諦めずに入れる() {
        let peek = Peek {
            idle: false,
            ..peek_ready()
        };
        let job = Job::deferred(1, "やって", true);
        assert!(matches!(
            decide_quiet(&job, &peek, Duration::ZERO, Duration::ZERO),
            Act::Wait(_)
        ));
        assert_eq!(
            decide_quiet(&job, &peek, Duration::ZERO, READY_WAIT),
            Act::WriteBody
        );
    }

    #[test]
    fn 本文の直後には確定キーを送らず待つ() {
        let job = Job {
            stage: Stage::Commit,
            ..Job::user(1, "やって")
        };
        assert!(matches!(
            decide_quiet(&job, &peek_ready(), Duration::ZERO, Duration::ZERO),
            Act::Wait(_)
        ));
        assert_eq!(
            decide_quiet(&job, &peek_ready(), COMMIT_DELAY, COMMIT_DELAY),
            Act::WriteCommit
        );
    }

    #[test]
    fn 確定キー不要の配達は本文だけで完了する() {
        let job = Job {
            stage: Stage::Commit,
            ..Job::deferred(1, "やって", false)
        };
        assert_eq!(
            decide_quiet(&job, &peek_ready(), Duration::ZERO, Duration::ZERO),
            Act::Done
        );
    }

    /// 入力欄に本文が残っていたら撃ち直す (これが「待機したまま」の救済)。
    #[test]
    fn 入力欄に残っていたら確定キーを撃ち直す() {
        let text = "テストを通してからコミットしてください";
        let peek = Peek {
            input: Some(format!("> {text}")),
            ..peek_ready()
        };
        let job = Job {
            stage: Stage::Verify,
            tries: 1,
            ..Job::user(1, text)
        };
        // 間隔は回を追うごとに広がるので、その待ちを過ぎてから撃つ。
        assert_eq!(
            decide_quiet(&job, &peek, COMMIT_RETRY_MAX, VERIFY_DELAY),
            Act::WriteCommit
        );
        // 待ちの途中では撃たない (起動中の相手へ連打しない)。
        assert!(matches!(
            decide_quiet(&job, &peek, Duration::ZERO, VERIFY_DELAY),
            Act::Wait(_)
        ));
    }

    #[test]
    fn 入力欄が空になっていれば完了() {
        let peek = Peek {
            input: Some("> ".into()),
            ..peek_ready()
        };
        let job = Job {
            stage: Stage::Verify,
            tries: 1,
            ..Job::user(1, "やって")
        };
        assert_eq!(
            decide_quiet(&job, &peek, VERIFY_DELAY, VERIFY_DELAY),
            Act::Done
        );
    }

    /// 撃ち直しは上限で必ず止まる (勝手に承認し続けない)。
    #[test]
    fn 撃ち直しは上限で止まる() {
        let text = "やってください";
        let peek = Peek {
            input: Some(text.into()),
            ..peek_ready()
        };
        // まだ余力のある回数 (上限より手前)。
        let job = Job {
            stage: Stage::Verify,
            tries: 1,
            ..Job::user(1, text)
        };
        // **止めるのは回数ではなく時間。**
        //
        // 回数で切ると、起動に手間取る相手 (MCP を立ち上げている Codex 等)
        // では 3 回とも起動中に当たって終わる。入力欄に本文が見えている =
        // まだ届いていない、という**証拠**があるうちは撃ち直す。
        assert_eq!(
            decide_quiet(&job, &peek, COMMIT_RETRY_MAX, Duration::from_secs(5)),
            Act::WriteCommit,
            "証拠があるのに撃ち直しをやめている"
        );
        // **入力欄に残っているのは「待ってよい理由」** ([`Holdup::Landing`])
        // なので、沈黙の時計は進まない — `GIVE_UP` では諦めない。
        assert_eq!(holdup(&job, &peek), Some(Holdup::Landing));
        assert_eq!(
            decide(&job, &peek, COMMIT_RETRY_MAX, Duration::ZERO, GIVE_UP),
            Act::WriteCommit,
            "証拠があるのに積んでからの総時間で諦めている"
        );
        // 最後の期限を過ぎたら**人へ返す** (黙って完了にしない)。
        assert_eq!(
            decide(&job, &peek, COMMIT_RETRY_MAX, Duration::ZERO, GIVE_UP_MAX),
            Act::GaveUp
        );
        // 回数の上限でも止まる (**承認プロンプトへ撃ち続けないための最後の砦**)。
        let spent = Job {
            tries: MAX_COMMIT_TRIES,
            ..job.clone()
        };
        assert_eq!(
            decide_quiet(&spent, &peek, COMMIT_RETRY_MAX, Duration::from_secs(5)),
            Act::GaveUp,
            "回数の上限を超えて撃ち続けている"
        );
        // 入力欄から消えていれば、届いたので完了でよい。
        let sent = Peek {
            input: Some(String::new()),
            ..peek_ready()
        };
        assert_eq!(
            decide_quiet(&job, &sent, VERIFY_DELAY, VERIFY_DELAY),
            Act::Done
        );
    }

    /// **承認待ちのまま止まり続けない。**
    ///
    /// 本文を書いたあと確定キーを送る段には上限が無く、承認プロンプトが
    /// 出ている相手では**入力欄に本文を置いたまま永久に待って**いた
    /// (実機: 指示が見えているのに何分経っても送られない)。
    /// 送ってしまうと承認への回答になるので、送らずに人へ返す。
    #[test]
    fn 承認待ちで止まったままにしない() {
        let text = "やってください";
        let peek = Peek {
            attention: true,
            input: Some(text.into()),
            ..peek_ready()
        };
        for stage in [Stage::Commit, Stage::Verify] {
            let job = Job {
                stage,
                ..Job::user(1, text)
            };
            // **承認待ちは「観測できる理由」**なので、沈黙の時計は進まない。
            assert_eq!(holdup(&job, &peek), Some(Holdup::Attention));
            // 待つ (承認が終われば送れるので、すぐ諦めない)。
            assert!(
                matches!(
                    decide(
                        &job,
                        &peek,
                        VERIFY_DELAY,
                        Duration::ZERO,
                        Duration::from_secs(1)
                    ),
                    Act::Wait(_)
                ),
                "stage={stage:?}: すぐ諦めている"
            );
            // **積んでから 120 秒経ったというだけでは諦めない** (相手は
            // モーダルに答えれば受け取れる。ここで捨てると 1 文字も届かない)。
            assert!(
                matches!(
                    decide(&job, &peek, VERIFY_DELAY, Duration::ZERO, GIVE_UP),
                    Act::Wait(_)
                ),
                "stage={stage:?}: 理由が見えているのに総時間で諦めた"
            );
            // 最後の期限を超えたら**人へ返す** (黙って待ち続けない)。
            assert_eq!(
                decide(&job, &peek, VERIFY_DELAY, Duration::ZERO, GIVE_UP_MAX),
                Act::GaveUp,
                "stage={stage:?}: 承認待ちのまま止まり続けている"
            );
        }
    }

    /// 入力欄が読めないときは撃ち直さない (誤爆より取りこぼしを選ぶ)。
    #[test]
    fn 入力欄が読めないときは撃ち直さない() {
        let job = Job {
            stage: Stage::Verify,
            tries: 1,
            ..Job::user(1, "やって")
        };
        assert_eq!(
            decide_quiet(&job, &peek_ready(), VERIFY_DELAY, VERIFY_DELAY),
            Act::Done
        );
    }

    #[test]
    fn 終了したセッションへは送らない() {
        let peek = Peek {
            running: false,
            ..peek_ready()
        };
        assert_eq!(
            decide_quiet(
                &Job::user(1, "やって"),
                &peek,
                Duration::ZERO,
                Duration::ZERO
            ),
            Act::Gone
        );
    }

    #[test]
    fn 待ちの上限を超えたら諦める() {
        let peek = Peek {
            idle: false,
            ..peek_ready()
        };
        let job = Job::deferred(1, "やって", true);
        assert_eq!(
            decide_quiet(&job, &peek, Duration::ZERO, GIVE_UP),
            Act::GaveUp
        );
    }

    #[test]
    fn 末尾断片は空白の揺れを吸収する() {
        let t = tail_key("あ  い\nう");
        assert!(!t.contains('\n'));
        assert!(still_pending(Some("│ あ い う   │"), &t));
        assert!(!still_pending(Some("│           │"), &t));
    }

    #[test]
    fn 空の本文は残留判定に使わない() {
        assert!(!still_pending(Some("なんでも"), ""));
    }
    /// **忙しい相手には確定キーを撃たない。**
    ///
    /// 実機の Codex は、手を動かしている最中の Enter を飲み込む。本文は
    /// 入力欄に入っているのに送信されず、2 通目以降が毎回止まっていた
    /// (1 通目だけ届いていたのは、起動直後で相手が待機していたから)。
    /// **1 通目と同じ条件を毎回作ってから撃つ。**
    #[test]
    fn 忙しい相手には確定キーを撃たない() {
        let text = "やってください";
        let busy = Peek {
            idle: false,
            input: Some(text.into()),
            ..peek_ready()
        };
        let job = Job {
            stage: Stage::Commit,
            ..Job::deferred(1, text, true)
        };
        // 手が動いている間は待つ。
        assert!(
            matches!(
                decide_quiet(&job, &busy, COMMIT_DELAY, Duration::from_secs(1)),
                Act::Wait(_)
            ),
            "忙しい相手へ撃っている"
        );
        // **待ちっぱなしにはしない。** 上限を過ぎたら撃って、効いたかを確かめる。
        assert_eq!(
            decide_quiet(&job, &busy, COMMIT_IDLE_WAIT, Duration::from_secs(30)),
            Act::WriteCommit,
            "静かにならない相手へ永久に届かない"
        );
        // 静かなら待たずに撃つ (1 通目と同じ道)。
        let quiet = Peek {
            idle: true,
            ..busy.clone()
        };
        assert_eq!(
            decide_quiet(&job, &quiet, COMMIT_DELAY, Duration::from_secs(1)),
            Act::WriteCommit
        );
    }

    /// **起動直後の相手には書かない。**
    ///
    /// 実機で Claude Code は起動から数秒、stdin へ書いても画面に 1 文字も
    /// 出なかった。Zaivern は書けたつもりで確定キーまで送り、配達を「完了」と
    /// 記録するのに、相手には何も届かない (Antigravity のログには指示が
    /// 144 件現れるのに、Claude Code のログは起動表示だけの 6KB で 0 件だった)。
    #[test]
    fn 受け取れない相手には書かない() {
        let job = Job::user(1, "やって");
        let not_yet = Peek {
            input_ready: false,
            ..peek_ready()
        };
        assert!(
            matches!(
                decide_quiet(&job, &not_yet, Duration::ZERO, Duration::from_secs(1)),
                Act::Wait(_)
            ),
            "受け取れない相手へ書いている"
        );
        // 受け取れるようになったら書く。
        assert_eq!(
            decide_quiet(&job, &peek_ready(), Duration::ZERO, Duration::from_secs(1)),
            Act::WriteBody
        );
        // **起動中は「観測できる理由」**なので、120 秒では諦めない
        // (起動に手間取る相手を、こちらの都合で締め出さない)。
        assert_eq!(holdup(&job, &not_yet), Some(Holdup::Starting));
        assert!(
            matches!(
                decide(&job, &not_yet, Duration::ZERO, Duration::ZERO, GIVE_UP),
                Act::Wait(_)
            ),
            "起動中と分かっているのに総時間で諦めた"
        );
        // **待ちっぱなしにはしない。** 最後の期限を過ぎたら人へ返す。
        assert_eq!(
            decide(&job, &not_yet, Duration::ZERO, Duration::ZERO, GIVE_UP_MAX),
            Act::GaveUp
        );
    }
}

#[cfg(test)]
mod paste_placeholder_tests {
    use super::*;

    /// **畳まれた貼り付けを「届いた」と読まない。**
    ///
    /// 実機の画面そのもの。Codex は長い本文を
    /// `[Pasted Content 2329 chars]` に畳んで見せるので、本文の末尾を
    /// 探す確認は必ず外れる。外れると `Act::Done` = 送信済みとして
    /// 記録され、**1 文字も届いていない担当が「作業中」と表示される**。
    /// 実機で 6 通中 2 通がこの形で消えた。
    #[test]
    fn 畳まれた貼り付けはまだ届いていない() {
        let tail = "最後まで終わらせて報告してください";
        for shown in [
            "[Pasted Content 2329 chars]",
            "[Pasted Content 2306 chars]",
            "[Pasted text #3 +103 lines]",
            "> [pasted content 12 chars]",
        ] {
            assert!(
                still_pending(Some(shown), tail),
                "畳まれた貼り付けを届いたと読んだ: {shown}"
            );
        }
    }

    /// **本当に消えていれば届いている。** 畳みの検出で、正常な送信を
    /// 「まだ残っている」と読み替えてはいけない (撃ち直しが止まらなくなる)。
    #[test]
    fn 入力欄が空なら届いている() {
        let tail = "最後まで終わらせて報告してください";
        assert!(!still_pending(Some(""), tail));
        assert!(!still_pending(Some("❯ "), tail));
        assert!(!still_pending(None, tail));
        // 人が別のことを打っていても、こちらの本文ではない。
        assert!(!still_pending(Some("git status を見せて"), tail));
    }

    /// **本文がそのまま見えている場合は、これまでどおり残っている扱い。**
    #[test]
    fn 本文が見えていれば残っている() {
        let tail = "最後まで終わらせて報告してください";
        assert!(still_pending(
            Some("… 最後まで終わらせて報告してください"),
            tail
        ));
    }

    /// **畳みの見出しはカタログ 1 か所で持つ。**
    /// 送信側に CLI ごとの分岐を作らない (増えるたびに 2 か所直すことになる)。
    #[test]
    fn 畳みの見出しはカタログが持つ() {
        let src = include_str!("submit.rs").replace("\r\n", "\n");
        let body = src
            .split("pub fn still_pending")
            .nth(1)
            .and_then(|t| t.split("\n}\n").next())
            .expect("still_pending がある");
        assert!(
            body.contains("agents::looks_like_pending_paste"),
            "畳みの判定を送信側に書いている"
        );
        // **送信側に CLI ごとの分岐を作らない**ことは
        // `agents::tests::エージェントごとの癖はカタログにだけ置く` が
        // リポジトリ全体で見張っている (ここで二重に持たない)。
    }
}

#[cfg(test)]
mod startup_modal_tests {
    use super::*;

    /// 実機の画面そのもの。起動直後に出るフォルダ信頼確認は、答えるまで
    /// `attention` を立てたまま入力欄を塞ぐ。
    fn modal_up() -> Peek {
        Peek {
            running: true,
            // 起動したばかりなので、まだ受け取れない
            input_ready: false,
            idle: false,
            // フォルダ信頼確認 (Yes, I trust this folder / No, exit)
            attention: true,
            bracketed: true,
            input: None,
        }
    }

    /// 確認に答え終わって、普通のプロンプトへ戻った状態。
    fn answered() -> Peek {
        Peek {
            running: true,
            input_ready: true,
            idle: true,
            attention: false,
            bracketed: true,
            input: None,
        }
    }

    /// **起動時のモーダルで諦めない。**
    ///
    /// 実機 (Antigravity の担当 2 体): 端末の生ログが 3.5KB (起動表示のみ)
    /// のまま 1 バイトも増えず、指示が 1 文字も届かないまま 28 分放置された。
    /// 原因は諦めの予算が**積んでからの総時間 120 秒固定**だったこと —
    /// モーダルが開いている間は書けないので、**書く前に予算を使い切る**。
    ///
    /// 時刻は論理時刻 (実時間を待たない)。`Instant` は起点にするだけで、
    /// 進めるのは足し算。
    #[test]
    fn 起動時のモーダルで諦めない() {
        let t0 = Instant::now();
        let mut p = Pending::new(Job::user(1, "実装して報告してください"), t0);
        let modal = modal_up();

        // モーダルが開いたまま、旧の予算 (120 秒) の 2 倍を過ぎるまで進める。
        let mut t = t0;
        let step = POLL;
        while t.saturating_duration_since(t0) < GIVE_UP * 2 {
            t += step;
            let act = p.act(&modal, t);
            assert!(
                matches!(act, Act::Wait(_)),
                "モーダルが開いている間に {act:?} を返した ({:?} 時点)",
                t.saturating_duration_since(t0)
            );
        }

        // 人がモーダルへ答えた。**ここで初めて書ける** — 旧の実装では
        // すでに `GaveUp` 済みで、この一手が永久に来なかった。
        let act = p.act(&answered(), t);
        assert_eq!(
            act,
            Act::WriteBody,
            "確認が終わったのに本文を書かない (諦めたまま)"
        );
    }

    /// **理由が見えない沈黙は、これまでどおり [`GIVE_UP`] で切る。**
    /// 「待ちを延ばす」が「永久に待つ」にならないことの裏取り。
    #[test]
    fn 理由の無い沈黙はこれまでどおり諦める() {
        let t0 = Instant::now();
        // 受け取れる・承認待ちでもない。それでも進まない相手 (Idle にならない
        // 自動配達) は、待ってよい理由が 1 つも無い。
        let quiet = Peek {
            idle: false,
            ..answered()
        };
        let mut p = Pending::new(Job::deferred(1, "実装して報告してください", true), t0);
        assert!(holdup(&p.job, &quiet).is_none());
        assert!(matches!(p.act(&quiet, t0 + POLL), Act::Wait(_)));
        assert_eq!(p.act(&quiet, t0 + GIVE_UP), Act::GaveUp);
    }

    /// **理由が見えていても、人へ返す道は残す。**
    /// モーダルが永久に閉じない相手を、黙って抱え続けない。
    #[test]
    fn 閉じないモーダルは最後に人へ返す() {
        let t0 = Instant::now();
        let mut p = Pending::new(Job::user(1, "実装して報告してください"), t0);
        let modal = modal_up();
        // 途中は延び続ける。
        assert!(matches!(p.act(&modal, t0 + GIVE_UP * 3), Act::Wait(_)));
        // 最後の期限で必ず返る。
        assert_eq!(p.act(&modal, t0 + GIVE_UP_MAX), Act::GaveUp);
    }

    /// **証拠の無い書き直しは、沈黙の時計を巻き戻さない。**
    ///
    /// 同じ段への打ち直し (`Commit` → `Commit`) で時計を戻すと、入力欄に
    /// 何も現れないまま本文を書き続ける輪が [`GIVE_UP`] で止まらなくなる。
    #[test]
    fn 同じ段への書き直しでは沈黙の時計を戻さない() {
        let t0 = Instant::now();
        let text = "実装してください。最後まで終わらせて報告してください";
        let mut p = Pending::new(Job::user(1, text), t0);
        // 書けた (Ready → Commit)。ここでは時計が進む。
        p.advance(Stage::Commit, t0);
        // **同じ段へ進めても沈黙の時計は戻らない。**
        //
        // 戻すと、同じ段で何かを繰り返す限り永久に諦められなくなる。
        // (確定キーの手前で入力欄を読む関門は撤回した —
        //  実機で 3 回退行を生み、利益はゼロだった。`withdrawn_gate_tests`)
        let quiet = Peek {
            idle: true,
            ..answered()
        };
        let before = p.quiet_at;
        p.advance(Stage::Commit, t0 + COMMIT_DELAY);
        assert_eq!(p.quiet_at, before, "同じ段への前進で時計が戻った");
        // 段が変われば戻る (そこは進捗なので)。
        p.advance(Stage::Verify, t0 + COMMIT_DELAY);
        assert_ne!(p.quiet_at, before, "段が変わっても時計が戻らない");
        // 入力欄に本文が残ったまま (= 届いていない) なら、最後の期限で人へ返る。
        let landing = Peek {
            input: Some(p.job.text.clone()),
            idle: true,
            ..answered()
        };
        assert_eq!(p.act(&landing, t0 + GIVE_UP_MAX), Act::GaveUp);
        // 消えていれば届いたので完了 (撤回で失敗検出を殺していない)。
        assert_eq!(p.act(&quiet, t0 + GIVE_UP_MAX), Act::Done);
    }
}

#[cfg(test)]
mod withdrawn_gate_tests {
    /// **入力欄の読みを、確定キーの関門にしない。**
    ///
    /// 一晩の実測で 3 回退行を生み、確認できた利益はゼロだった:
    ///
    /// | 症状 | 実測 |
    /// |---|---|
    /// | 上限が無く同じ本文を書き続けた | Codex へ **806 回** |
    /// | 起動中を「落ちた」と誤認して諦めた | 書き込み 19 件・配り直しの繰り返し |
    /// | 読めない囲みを「落ちた」と誤認した | Codex に**確定キーが 0 回** (本文 9 回) |
    ///
    /// 入力欄の読み取りは CLI ごとに意味が違う。Codex は空ではなく
    /// **こちらの本文でもないもの** (`Ask Codex to do anything` の囲み) を
    /// 返すので、「読めていて別の何かがある」という*証拠らしきもの*が
    /// 常に成立してしまい、確定へ一度も進まなかった。
    ///
    /// 動機のほうは別の手で満たしてある:
    /// * 起動中に書かない → `agents::input_ready_ms` (`Stage::Ready`)
    /// * 承認待ち・処理中に撃たない → `holdup`
    /// * 届いていない証拠で撃ち直す → `Stage::Verify` の `still_pending`
    ///
    /// 同じ案が再提案されるのを防ぐため、**撤回した事実を番人で残す**
    /// (CLAUDE.md「試して駄目だった案は消さずに残すこと」)。
    #[test]
    fn 入力欄の読みを確定の関門にしない() {
        let src = include_str!("submit.rs").replace("\r\n", "\n");
        let body = src
            .split("        Stage::Commit => {")
            .nth(1)
            .and_then(|t| t.split("\n        Stage::Verify => {").next())
            .expect("Commit の腕がある");
        let code: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code.contains("input_seen") && !code.contains("still_pending"),
            "確定の手前で入力欄を読んでいる (撤回した関門が戻っている)"
        );
        // 撤回の経緯そのものが消えていないこと (消えると再提案される)。
        assert!(body.contains("撤回した"), "撤回の理由が消えている");
    }

    /// **`Verify` 側の判定は残っている。** 撤回で「届いていない証拠が
    /// あっても撃ち直さない」まで戻してはいけない。
    #[test]
    fn 届いていない証拠での撃ち直しは残す() {
        let src = include_str!("submit.rs").replace("\r\n", "\n");
        let verify = src
            .split("        Stage::Verify => {")
            .nth(1)
            .and_then(|t| t.split("\n    }\n}").next())
            .expect("Verify の腕がある");
        assert!(
            verify.contains("still_pending"),
            "入力欄に残っているかを見ていない"
        );
    }
}
