//! Renders `docs/CONTRACT.md` from the field registry.
//!
//! `kernel/tests/contract_doc.rs` compares the file in the repository with
//! this output byte for byte, and writes it when `HR_CONTRACT_DOC_WRITE` is set.

use std::borrow::Cow;
use std::fmt::Write as _;

use super::config::Ring;
use super::event::ConfigEventKind;
use super::field::{ALIASES, FIELDS, FieldPath, FieldSpec, aliases_covering};
use super::manage::{
    BASE_SELF_RIGHTS, MAX_HIDDEN_PATHS, MAX_LIST_ROWS, MAX_PERMS_ROWS, MAX_RIGHTS_PER_ROW,
    MAX_SHORT_LEN,
};
use super::perm::{Level, Verb};
use super::state::STATE_FIELDS;
use super::tg::{COMMANDS, ErrorCode, Exposure};

fn cell(text: &str) -> Cow<'_, str> {
    if text.contains('|') {
        Cow::Owned(text.replace('|', "\\|"))
    } else {
        Cow::Borrowed(text)
    }
}

fn write_default_cell(out: &mut String, spec: &FieldSpec) {
    if spec.default_note.is_empty() {
        let _ = write!(out, "`{}`", cell(spec.default));
    } else {
        let _ = write!(out, "`{}`（{}）", cell(spec.default), cell(spec.default_note));
    }
}

fn write_verbs_cell(out: &mut String, spec: &FieldSpec) {
    out.push_str("read");
    if spec.verbs.write {
        out.push_str(", write");
    }
    let path = FieldPath::parse(spec.path).expect("registry path is canonical");
    let mut aliases = aliases_covering(&path);
    if let Some(first) = aliases.next() {
        out.push_str("；别名 ");
        out.push_str(first.name);
        for alias in aliases {
            out.push('、');
            out.push_str(alias.name);
        }
    }
}

const EVENT_MEANING: &[(ConfigEventKind, &str)] = &[
    (ConfigEventKind::Created, "实例创建，差异是整棵树"),
    (ConfigEventKind::Edited, "一次成功的增量"),
    (ConfigEventKind::Retargeted, "只改了 `context.anchor` 的增量"),
    (ConfigEventKind::Paused, "`lifecycle.enabled` 由 true 变为 false"),
    (ConfigEventKind::Resumed, "`lifecycle.enabled` 由 false 变为 true"),
    (ConfigEventKind::Stopped, "`stop Tn [fire|all]`，备注记录范围"),
    (ConfigEventKind::Deleted, "`delete Tn`，撤销该代实例的全部运行权限并终止"),
    (ConfigEventKind::Expired, "到达 `limits.expires_at_us`"),
    (ConfigEventKind::Exhausted, "`limits.max_fires` 用尽"),
    (ConfigEventKind::Revoked, "note 为能力名列表时仅撤对应能力，fire 表示停发射，缺省表示内核终止实例"),
];

const LEVEL_MEANING: &[(Level, &str, &str)] = &[
    (Level::Use, "行使该权限", "宿主，或持有同一目标与权限 manage 的 Trigger"),
    (
        Level::Manage,
        "授予和收回自己发出的 use 授权；不含使用权",
        "宿主，或持有同一目标与权限 manage_manage 的 Trigger",
    ),
    (
        Level::ManageManage,
        "授予和收回 manage 授权；不含 manage，也不含使用权",
        "只能由宿主",
    ),
];

const VERB_MEANING: &[(Verb, &str)] = &[
    (Verb::Read, "读取配置字段；无前缀表示整棵配置树"),
    (Verb::Write, "写入配置字段；前缀覆盖子路径"),
    (Verb::Fire, "发射轮次；撤销即停止后续发射"),
    (Verb::Renew, "续订自己，不增加次数和寿命"),
    (Verb::Pause, "暂停新的发射，保留相位与额度"),
    (Verb::Resume, "恢复新的发射"),
    (Verb::Stop, "撤发射权，或彻底销毁"),
    (Verb::Delete, "撤销该代实例的全部运行权限并终止"),
    (Verb::Copy, "复制配置"),
    (Verb::New, "以该 Trigger 的前缀创建实例"),
    (Verb::Reincarnate, "发起新代际：旧代际退役，新实例得新编号"),
    (Verb::Hid, "物理键鼠操作"),
    (Verb::Tts, "语音输出"),
    (Verb::Hud, "屏幕输出"),
    (Verb::Virtual, "虚拟通道操作"),
    (Verb::Commit, "提交上下文"),
    (Verb::Revoke, "撤销其他权限"),
    (Verb::Signal, "发送信号"),
    (Verb::Run, "执行程序"),
    (Verb::View, "读取画面"),
    (Verb::DelegateFrame, "把帧委托给其他程序"),
];

const ERROR_MEANING: &[(ErrorCode, &str)] = &[
    (ErrorCode::Syntax, "命令行畸形：缺参数、多余记号、JSON 不闭合或转义错误"),
    (ErrorCode::UnknownCommand, "第一个词不是 tg 命令"),
    (ErrorCode::Ring, "来源 Trigger 的 Ring 不暴露该命令，或 Ring 方向不允许"),
    (
        ErrorCode::Permission,
        "没有有效授权，或试图给自己授权、撤销他人签发的授权",
    ),
    (ErrorCode::UnknownField, "字段路径不在注册表里"),
    (
        ErrorCode::Immutable,
        "字段不能由增量编辑：immutable、runtime 或 new_generation",
    ),
    (ErrorCode::VersionConflict, "增量里的 `v` 与当前版本不符"),
    (ErrorCode::Budget, "准入拒绝，或没有空闲槽位"),
    (ErrorCode::NotFound, "Trigger、锚点或授权不存在"),
    (
        ErrorCode::Invalid,
        "其它拒绝：类型不符、非可选字段写 null、校验不通过、补丁为空、重复授权",
    ),
];

fn verb_kind(verb: Verb) -> &'static str {
    match verb {
        Verb::Read | Verb::Write => "字段",
        _ if verb.is_capability() => "运行能力",
        _ => "生命周期",
    }
}

fn ring_name(ring: Ring) -> &'static str {
    match ring {
        Ring::System => "system（Ring 0）",
        Ring::Supervisor => "supervisor（Ring 1）",
        Ring::Reactor => "reactor（Ring 2）",
    }
}

fn write_base_rights(out: &mut String) {
    for (index, verb) in BASE_SELF_RIGHTS.iter().enumerate() {
        if index > 0 {
            out.push('、');
        }
        let _ = write!(out, "`{}`", verb.as_str());
    }
}

/// The permission model and the `tg` grammar, sections 7 and 8.
fn render_permissions_and_tg(out: &mut String) {
    out.push_str(
        "\n## 7. 权限模型\n\
         \n\
         权限对象是（持有者，目标 Trigger，动词[:路径前缀]）。只有 `read` 与 `write` 带路径前缀，\
         前缀覆盖子路径，没有前缀覆盖整棵配置树。实现见 `kernel/src/contract/perm.rs`。\n\
         \n\
         ### 7.1 三级权限\n\
         \n\
         | 级别 | tg 写法 | 含义 | 谁可以授予 |\n\
         |---|---|---|---|\n",
    );
    for (level, meaning, issuer) in LEVEL_MEANING {
        let _ = writeln!(
            out,
            "| `{}` | `{}right` | {} | {} |",
            level.as_str(),
            level.mark(),
            cell(meaning),
            cell(issuer),
        );
    }
    out.push_str(
        "\n\
         三级相互独立：manage 不含 use，manage_manage 不含 manage。常用别名（`text`、`ms`、`effort`、`capture`、\
         `tools`、`tg`、`ctx`、`fresh`）是 `write:<前缀>` 的简写，见第 3 节。\n\
         \n\
         ### 7.2 动词\n\
         \n\
         | 动词 | 类别 | 路径前缀 | 含义 |\n\
         |---|---|---|---|\n",
    );
    for (verb, meaning) in VERB_MEANING {
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} |",
            verb.as_str(),
            verb_kind(*verb),
            if verb.takes_path() { "可选" } else { "无" },
            cell(meaning),
        );
    }
    out.push_str(
        "\n\
         ### 7.3 授权规则\n\
         \n\
         1. 签发者是宿主时建立根授权。签发者是 Trigger 时必须同时满足：持有者不是自己；\
         Ring 方向允许（Ring 0 可管三层，Ring 1 可管 1 和 2，Ring 2 只能管 2）；\
         持有同一目标与权限的上一级管理权（授予 use 需要 manage，授予 manage 需要 manage_manage）；\
         不超过宿主为该（持有者，目标，权限）设的上限。\n\
         2. 每项授权只有一个上游。撤销一项授权使依赖它的全部下游授权同时失效；\
         重新授权得到新编号，不复活旧授权。\n\
         3. Trigger 只能收回自己签发的授权，不能撤销宿主根授权；宿主可以收回任何授权。\n\
         4. Trigger 删除时，持有者或目标是它的授权全部失效。\n\
         5. 宿主为（持有者，目标，权限）设的上限只在签发时检查，宿主自己签发的根授权不受上限约束；\
         更具体的路径前缀覆盖更宽的前缀。\n\
         \n\
         ### 7.4 视图\n\
         \n\
         - `check` 返回第一条未撤销且前缀覆盖的 use 授权；`visible_fields` 按叶子逐项判断可读性。\n\
         - `list`、`who_can` 给出每项授权的签发者、是否根授权、上游链与签发时间。\n\
         \n\
         ## 8. tg 语法\n\
         \n\
         命令行是空白分隔的记号，最后一个记号可以是 JSON 对象。解析只输出命令，不做副作用；\
         实现见 `kernel/src/contract/tg.rs` 与 `kernel/src/contract/manage.rs`。\n\
         \n\
         ### 8.1 命令\n\
         \n\
         | 命令 | 含义 |\n\
         |---|---|\n",
    );
    for (syntax, meaning) in COMMANDS {
        let _ = writeln!(out, "| `{}` | {} |", cell(syntax), cell(meaning));
    }
    out.push_str(
        "\n\
         - 增量用字段树自己的名字，不接受别名；`set`、`extend` 与 `reincarnate` 可带顶层 `\"v\": N`。\n\
         - `grant` 与 `revoke` 的级别写在权限之后的独立记号里：`@` 是 manage，`@@` 是 manage_manage，不写是 use。\n\
         - `new` 的锚点是 `base`、`self`、`Tn` 或 `C<id>`；`base`、`self`、`C<id>` 要求对本轮来源的 new 权，\
         `self` 还要 commit 权。新实例沿用锚点 Trigger 的 limits。\n\
         - 新实例默认 Ring 2，只有对自身的基础运行权：",
    );
    write_base_rights(out);
    out.push_str(
        "。创建者得到它对锚点（或被复制者）持有的 use 权，运行能力动词除外，不得到管理权；\
         这些镜像由宿主签发，但上游是它在锚点上的那项授权，不超过它，也随它失效。\
         `copy` 不复制授权、在途状态与已消耗次数。\n\
         - `reincarnate Tn {json}`：要求对 Tn 的 reincarnate 使用权，且调用者的 Ring 管得到 Tn 的 Ring；\
         以 Tn 当前配置为底按创建规则应用增量，只有它能给出 `identity.ring` 与 `identity.scope`，\
         其余写到的叶子仍需 write 授权；新实例的 Ring 不得高于调用者。新实例由宿主分配编号 `T<n>.<代际+1>`，\
         并像 `new` / `copy` 一样经过宿主准入；旧代际退役。授权不继承：提到旧实例的授权全部失效，\
         新实例只有对自身的基础运行权，以及创建者对旧实例 use 权的镜像（不含 manage，不含运行能力动词；\
         被镜像的授权已随旧实例失效，所以这些是宿主根授权）。\
         新代际的 owner 是调用者，补丁里写别的 owner 会被拒绝。任何拒绝都不改变旧实例。\n\
         - `stop Tn fire` 只产生撤 FIRE 的效果并把状态置为 revoked，不改权限存储：\
         契约层的 fire 动词与内核权限位是两套模型，执行方以效果与状态为准。\n\
         - 权限先于存在：没有相应授权的调用者，无论目标 Trigger、锚点或授权是否存在，得到的都是同一个权限错误；\
         只有有权者才看得到 not_found 与“他人签发”的区别。`perms Tn` 对没有授权的目标与不存在的目标给出相同的空结果。\n\
         \n\
         ### 8.2 Ring 暴露\n\
         \n\
         | Ring | 默认暴露 | 宿主打开完整语法 |\n\
         |---|---|---|\n",
    );
    for ring in [Ring::System, Ring::Supervisor, Ring::Reactor] {
        let default = Exposure::for_ring(ring);
        let complete = Exposure::complete(ring);
        if complete.is_complete() {
            let _ = writeln!(
                out,
                "| {} | `{}` | `{}` |",
                ring_name(ring),
                default.grammar(),
                complete.grammar(),
            );
        } else {
            let _ = writeln!(
                out,
                "| {} | `{}` | 不开放 |",
                ring_name(ring),
                default.grammar(),
            );
        }
    }
    out.push_str(
        "\n\
         暴露只决定哪些命令可以出现在命令行上，不授予任何权限；解析与执行两层都检查 Ring 策略，\
         历史里见过完整语法也不能执行。Ring 2 在任何语法检查之前判定：除 `+` 与 `Tn+` 外的任何行，\
         无论多长、多畸形，都是 ring 错误。\n\
         \n\
         ### 8.3 错误码\n\
         \n\
         | 码 | 含义 |\n\
         |---|---|\n",
    );
    for (code, meaning) in ERROR_MEANING {
        let _ = writeln!(out, "| `{}` | {} |", code.as_str(), cell(meaning));
    }
    let _ = write!(
        out,
        "\n\
         ### 8.4 回执与效果\n\
         \n\
         - Functions 轮次得到 JSON 回执；Compact 与 Symbols 轮次得到不超过 {MAX_SHORT_LEN} 个字符的极短文本。\n\
         - `list` 至多 {MAX_LIST_ROWS} 行、每行至多 {MAX_RIGHTS_PER_ROW} 项权限，每项带签发者与是否根授权；\
         `perms` 至多 {MAX_PERMS_ROWS} 项，带完整来源链；超出部分只给数量。\n\
         - `get` 只给出可读的叶子；不可读的叶子按路径排序后列在 `hidden` 里，至多 {MAX_HIDDEN_PATHS} 条，\
         不给总数；运行状态整块可见需要对该目标有任意 read 授权。\n\
         - 归约器不碰内核，只给出待执行的效果：撤哪些权限位、注册哪个子 Trigger、暂停、恢复、退役、续订、重新准入、\
         产生哪个新代际。\n",
    );
}

/// The whole document.
pub fn render() -> String {
    let mut out = String::with_capacity(24 * 1024);
    out.push_str(
        "# Trigger 契约字段表\n\
         \n\
         本文件由 `kernel/src/contract` 的字段注册表生成，不要手改。\n\
         \n\
         - 生成：在 `kernel` 目录运行 `HR_CONTRACT_DOC_WRITE=1 cargo test --offline --all-features --test contract_doc`\n\
         - 核对：`cargo test --offline --all-features --test contract_doc`（仓库里的本文件与生成结果逐字节比较）\n\
         - 字段树以 `docs/ARCHITECTURE.md` 第 3 节为准；第 7、8 节由权限存储与 tg 语法生成。\n\
         \n\
         ## 1. 字段表\n\
         \n",
    );
    let _ = write!(
        out,
        "共 {} 个叶子字段。路径里的 `[*]` 表示数组的任意下标。\n\n",
        FIELDS.len()
    );
    out.push_str(
        "| 路径 | 类型 | 默认值 | 变更类别 | 预算影响 | 权限动词 | 说明 | 校验规则 | 来源 |\n\
         |---|---|---|---|---|---|---|---|---|\n",
    );
    for spec in FIELDS {
        let _ = write!(
            out,
            "| `{}` | {} | ",
            spec.path,
            cell(&spec.ty.label()),
        );
        write_default_cell(&mut out, spec);
        let _ = write!(out, " | {} | {} | ", spec.change, spec.budget);
        write_verbs_cell(&mut out, spec);
        let _ = writeln!(
            out,
            " | {} | {} | {} |",
            cell(spec.doc),
            cell(spec.rule),
            spec.source,
        );
    }

    out.push_str(
        "\n## 2. 列的含义\n\
         \n\
         变更类别：\n\
         \n\
         - `immutable`：创建后不可改。\n\
         - `new_generation`：改动即新代际，旧引用失效；`set` 增量不接受并返回专门的拒绝原因，只能在创建、复制或受权的 `reincarnate` 时给出。\n\
         - `drain`：在途轮次保留配置快照，排空后生效。\n\
         - `hot`：对后续轮次立即生效。\n\
         - `runtime`：不可编辑，只能观察。\n\
         \n\
         预算影响：\n\
         \n\
         - `none`：不需要重新准入。\n\
         - `re_admit`：改动后需要重新准入（周期、次数、来源类型、目标类型、额度）。\n\
         \n\
         权限动词：读 `read`、写 `write`，作用于路径前缀，前缀覆盖子路径。`immutable` 与 `runtime` 字段只有 `read`。\n\
         \n\
         来源：\n\
         \n\
         - U 编号对应最初的使用需求。\n\
         - A 编号和 DESIGN.md 行号对应早期设计提议。\n\
         - P 编号对应早期方案。这些历史编号用于追溯，公开版不含原始讨论。\n\
         - 实现需要：写明理由。\n\
         \n\
         ## 3. 权限别名\n\
         \n\
         | 别名 | 覆盖前缀 | 动词 |\n\
         |---|---|---|\n",
    );
    for alias in ALIASES {
        let _ = writeln!(out, "| `{}` | `{}` | write |", alias.name, alias.prefix);
    }

    out.push_str(
        "\n## 4. 增量语义\n\
         \n\
         - 增量是嵌套 JSON，用字段树自己的名字；对象逐层展开，结构体数组按下标定位（第 0 项对应下标 0）。\n\
         - 每个 JSON 叶子解析成规范路径，例如 `input.blocks[0].text`、`capture.feeds[1].formats`。\n\
         - 可选叶子（默认值为 `null`）和可选对象写 `null` 表示清空；非可选字段与数组元素的 `null` 仍然拒绝。\n\
         - 数组位置写 `{\"$remove\": [下标...]}` 删除元素：下标按删除前的数组计，可多个，按降序删除；同一条增量里其他数组的下标定位先合并，再执行删除。删除不存在的下标、重复下标、`$remove` 与普通键混写都整条拒绝。\n\
         - 下标超出当前长度的元素表示追加，新元素未给出的叶子取注册表默认值。\n\
         - 增量有界：序列化后至多 256 KiB，点名的叶子至多 2048 个，下标最多超出当前数组长度 8 个，列表长度上限（见字段表）同样在展开前检查；超限在展开前拒绝。\n\
         - 未知字段、非可选字段的 `null`、类型不符、变更类别为 `immutable` / `new_generation` / `runtime` 的字段，任一出现即整条拒绝，原配置不变。\n\
         - 编辑后的整棵树按 `validate` 校验，任一条规则不满足即整条拒绝。\n\
         - 返回值列出增量点名的每个叶子的前后值；追加的元素列出全部叶子；物化可选对象时，同一对象里未点名的兄弟叶子也列入差异；被清空或被删除的叶子 `after` 为 `null`，被删元素按删除前的下标记录。\n\
         - 没有任何叶子实际变化的增量（包括空增量）返回专门的拒绝 `NoChange`，不递增版本、不产生事件。\n\
         - **hot `limits.expires_at_us` 缩短。** 只改到期时刻的增量可以在仍晚于当前 `now` 时直接缩短到已排定的下一次定时 `due` 之前：它是合法的 hot 编辑，不重排/不重新准入该实例，运行时在到期时刻将其置为 `expired`，该 `due` 不再发射（也不会补发）。若增量同时改动 `source` 或 `schedule` 等决定发射时刻的叶子，仍按新的（或已经排定的）定时槽位落在到期时刻或之后拒绝 `NeverFires`；到期时刻不晚于 `now` 仍由 `validate` 拒绝；权限、预算与乐观版本检查不因这类 hot 编辑而绕过。`limits` 的其它 hot 叶子（例如降低 `limits.max_fires`）同样不重排/不按 `NeverFires` 拒绝，只更新边界；`re_admit` 字段仍按字段表重新准入。\n\
         - 顶层 `\"v\": N` 是乐观并发条件，由带版本的入口读取；纯函数 `apply_delta` 不认识 `v`。\n\
         \n\
         ## 5. 运行状态\n\
         \n\
         只读，不在增量里。\n\
         \n\
         | 字段 | 类型 | 含义 |\n\
         |---|---|---|\n",
    );
    for (name, ty, meaning) in STATE_FIELDS {
        let _ = writeln!(out, "| `{}` | {} | {} |", name, cell(ty), cell(meaning));
    }

    out.push_str(
        "\n## 6. 变更事件\n\
         \n\
         每个事件含操作者 `by`（`host` / `system` / `trigger`）、时间 `at_us`、版本 `version`、前后配置与逐叶子差异 `changes`。\n\
         \n\
         | 事件 | 含义 |\n\
         |---|---|\n",
    );
    for (kind, meaning) in EVENT_MEANING {
        let _ = writeln!(out, "| `{}` | {} |", kind.as_str(), cell(meaning));
    }
    render_permissions_and_tg(&mut out);
    out
}
