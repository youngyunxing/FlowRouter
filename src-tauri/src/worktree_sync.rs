//! 工作区自动合并与用户指令提交合并（`docs/dispatcher-prd.md` §11「2026-12-25 全自动修订」）：
//! - 跑完自动把工作树改动原子合入主工作区：`git apply --check` → `git apply`（不带 `--reject` / `--index` / `--3way`，全有或全无，不动 `HEAD`、不 commit）；
//! - 幂等：`git apply --check --reverse` 已通过说明该补丁已在工作区中 → 跳过不重复应用（无需额外状态表，重启后同样幂等）；
//! - 安全：worktree 一律由后端按 `project_id` 从 `storage` Task 记录解析并校验与主仓共享 git common dir，拒绝前端传任意路径；
//! - 用户说「提交」才执行：`git add -A` → fast 档模型生成单行 message（失败回退确定文案）→ `git commit -F`（尊重仓库 hooks）；
//!   仅清理与提交后新 HEAD 内容完全一致、且无未跟踪非忽略文件的 worktree（零代码丢失）。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::autonomy::store::{ensure_private_dir, ensure_private_file, truncate_chars};

#[derive(Clone, Debug)]
pub(crate) struct WorktreeTarget {
    pub task_id: String,
    pub worktree_path: PathBuf,
    pub branch: String,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConflictedWorktree {
    pub task_id: String,
    pub branch: String,
    pub reason: String,
    #[serde(default)]
    pub conflict_files: Vec<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMergeReport {
    pub applied: Vec<String>,
    pub skipped_already: Vec<String>,
    pub skipped_empty: Vec<String>,
    pub conflicted: Vec<ConflictedWorktree>,
    /// 纯文本补丁套用冲突、但经 git merge-tree 三方合并成功并落地的任务（用于透明汇报）
    #[serde(default)]
    pub three_way_merged: Vec<String>,
    /// 内容已在当前分支 HEAD 中的来源项（其提交已被 `git merge-base --is-ancestor` 命中或快照树与 HEAD 完全一致）：
    /// 无需再合入主工作区，也绝不应提示「说『提交』我再自动提交」。
    #[serde(default)]
    pub in_current_branch: Vec<String>,
    pub summary: String,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConflictResolvePlan {
    pub resolve_path: String,
    pub branch: String,
    pub base_commit: String,
    pub conflict_files: Vec<String>,
    pub backup_dir: String,
    pub summary: String,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConflictFinalizeReport {
    pub ok: bool,
    pub landed_files: Vec<String>,
    pub summary: String,
    pub reason: Option<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CommitMergeReport {
    pub committed: bool,
    pub commit_hash: Option<String>,
    pub message: String,
    pub merged_summary: String,
    pub removed_task_ids: Vec<String>,
    pub summary: String,
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("调用 git 失败：{e}"))
}

fn git_str(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = git_output(cwd, args)?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(truncate_chars(&err, 200).0);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn prepare_tmp_dir() -> Result<PathBuf, String> {
    let home = crate::platform::home_dir().ok_or_else(|| "找不到用户目录".to_string())?;
    let dir = home.join(".nezha").join("worktree-sync");
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn write_private_tmp(dir: &Path, name_hint: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    ensure_private_dir(dir)?;
    let hash = sha256_hex(name_hint.as_bytes());
    let p = dir.join(format!("tmp-{}-{}.dat", &hash[..12], chrono::Local::now().timestamp_millis()));
    fs::write(&p, bytes).map_err(|e| format!("写临时补丁文件失败：{e}"))?;
    ensure_private_file(&p)?;
    Ok(p)
}

fn git_output_env(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<Output, String> {
    let mut c = Command::new("git");
    c.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().map_err(|e| format!("调用 git 失败：{e}"))
}

fn snapshot_worktree_tree(wt: &Path, tmp_dir: &Path, label: &str) -> Result<String, String> {
    ensure_private_dir(tmp_dir)?;
    let safe_label: String = label.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    let idx = tmp_dir.join(format!(".merge-idx-{}-{}.tmp", safe_label, chrono::Local::now().timestamp_millis()));
    let idx_str = idx.to_string_lossy().to_string();
    let _ = fs::remove_file(&idx);
    let env = [("GIT_INDEX_FILE", idx_str.as_str())];
    let r = (|| -> Result<String, String> {
        let rt = git_output_env(wt, &["read-tree", "HEAD"], &env)?;
        if !rt.status.success() {
            return Err("临时 index read-tree 失败".to_string());
        }
        let add = git_output_env(wt, &["add", "-A"], &env)?;
        if !add.status.success() {
            return Err("临时 index add 失败".to_string());
        }
        let tree_out = git_output_env(wt, &["write-tree"], &env)?;
        if !tree_out.status.success() {
            return Err("临时 write-tree 失败".to_string());
        }
        Ok(String::from_utf8_lossy(&tree_out.stdout).trim().to_string())
    })();
    let _ = fs::remove_file(&idx);
    r
}

fn build_worktree_patch_with_temp_index(wt: &Path, base: &str, tmp_dir: &Path, task_id: &str) -> Result<Vec<u8>, String> {
    let tree_sha = snapshot_worktree_tree(wt, tmp_dir, task_id)?;
    let diff = git_output(wt, &["diff", "--binary", "--full-index", base, &tree_sha])?;
    if !diff.status.success() {
        return Err("临时 diff 失败".to_string());
    }
    Ok(diff.stdout)
}

fn same_git_common_dir(project_root: &Path, wt: &Path) -> bool {
    let Ok(a) = git_str(project_root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) else { return false };
    let Ok(b) = git_str(wt, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) else { return false };
    let ca = PathBuf::from(&a).canonicalize().unwrap_or_else(|_| PathBuf::from(a));
    let cb = PathBuf::from(&b).canonicalize().unwrap_or_else(|_| PathBuf::from(b));
    ca == cb
}

/// 纯同步核心：把指定 worktrees 的全部改动（含分支 commit 与未 commit、未跟踪新文件）原子合入主工作区。
/// 主仓 `HEAD` 不变、不产生 commit；已合入补丁通过 reverse check 幂等跳过。
pub(crate) fn merge_worktrees_to_main_sync(
    project_root: &Path,
    targets: &[WorktreeTarget],
    tmp_dir: &Path,
) -> WorkspaceMergeReport {
    let mut report = WorkspaceMergeReport::default();
    let root_canon = match project_root.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            report.summary = "主项目目录不存在，跳过工作区合并".into();
            return report;
        }
    };
    let Ok(main_head) = git_str(&root_canon, &["rev-parse", "HEAD"]) else {
        report.summary = "主仓库尚无可用的 HEAD commit，未自动合并（避免丢失基线）".into();
        return report;
    };
    let main_head_tree = git_str(&root_canon, &["rev-parse", &format!("{main_head}^{{tree}}")]).ok();

    let mut seen_tasks: BTreeSet<&str> = BTreeSet::new();
    for t in targets {
        if !seen_tasks.insert(t.task_id.as_str()) {
            continue;
        }
        let Ok(wt) = t.worktree_path.canonicalize() else {
            report.conflicted.push(ConflictedWorktree { task_id: t.task_id.clone(), branch: t.branch.clone(), reason: "worktree 目录已不存在".into(), conflict_files: Vec::new() });
            continue;
        };
        if wt == root_canon {
            // 非隔离 worktree（就在主目录执行）：改动本来就在主工作区，无需 apply
            report.skipped_already.push(t.task_id.clone());
            continue;
        }
        if !same_git_common_dir(&root_canon, &wt) {
            report.conflicted.push(ConflictedWorktree { task_id: t.task_id.clone(), branch: t.branch.clone(), reason: "目录不属于当前项目同一 git 仓库，已拒绝跨仓合并".into(), conflict_files: Vec::new() });
            continue;
        }

        // 若来源完整快照树已与主分支 HEAD 树完全一致（例如子会话已直接把改动 commit 进当前分支），
        // 无需再打补丁，归入「已在当前分支」单独口径汇报，避免误导成「无文件改动」并提示去提交。
        let wt_tree_sha = snapshot_worktree_tree(&wt, tmp_dir, &t.task_id).unwrap_or_default();
        if !wt_tree_sha.is_empty() {
            if let Some(head_tree) = main_head_tree.as_deref() {
                if wt_tree_sha == head_tree {
                    report.in_current_branch.push(t.task_id.clone());
                    continue;
                }
            }
        }

        // 用临时 GIT_INDEX_FILE 生成含未跟踪新文件的完整 diff（绝不再往 worker 真实 index 写 `git add -N` 占位，避免污染 status 与阻止 worktree remove）
        let base = git_str(&wt, &["merge-base", "HEAD", &main_head]).unwrap_or_else(|_| main_head.clone());
        let patch = if !wt_tree_sha.is_empty() {
            git_output(&wt, &["diff", "--binary", "--full-index", &base, &wt_tree_sha])
                .ok()
                .filter(|o| o.status.success())
                .map(|o| o.stdout)
                .unwrap_or_default()
        } else {
            build_worktree_patch_with_temp_index(&wt, &base, tmp_dir, &t.task_id).unwrap_or_default()
        };
        // 工作副本分支 HEAD 是否已被当前分支 HEAD 包含（只读 git merge-base --is-ancestor，不影响 apply 流程）。
        // 若 HEAD 已被主分支包含且没有额外未提交改动，归入「已在当前分支」，绝不提示「无文件改动/去提交」。
        let wt_head_in_main = wt_head_is_ancestor(&root_canon, &wt, &main_head);

        if patch.iter().all(|b| b.is_ascii_whitespace()) {
            if wt_head_in_main {
                report.in_current_branch.push(t.task_id.clone());
            } else {
                report.skipped_empty.push(t.task_id.clone());
            }
            continue;
        }

        let Ok(patch_file) = write_private_tmp(tmp_dir, &format!("patch-{}", t.task_id), &patch) else {
            report.conflicted.push(ConflictedWorktree { task_id: t.task_id.clone(), branch: t.branch.clone(), reason: "写临时补丁失败".into(), conflict_files: Vec::new() });
            continue;
        };
        let pf_str = patch_file.to_string_lossy().to_string();

        // 已在工作区中（reverse 预检通过）→ 幂等跳过
        let already = matches!(
            git_output(&root_canon, &["apply", "--check", "--reverse", "--whitespace=nowarn", &pf_str]),
            Ok(ref o) if o.status.success()
        );
        if already {
            let _ = fs::remove_file(&patch_file);
            report.skipped_already.push(t.task_id.clone());
            continue;
        }

        let check = git_output(&root_canon, &["apply", "--check", "--whitespace=nowarn", &pf_str]);
        let mut applied_ok = match check {
            Ok(ref o) if o.status.success() => {
                // 不加 --reject / --index / --3way → git apply 全有或全无，不动暂存区与 HEAD
                matches!(git_output(&root_canon, &["apply", "--whitespace=nowarn", &pf_str]), Ok(ref a) if a.status.success())
            }
            _ => false,
        };
        let _ = fs::remove_file(&patch_file);

        if applied_ok {
            report.applied.push(t.task_id.clone());
            continue;
        }

        // 纯文本补丁套用失败（主工作区后续改动或前序已合部分重叠）→ 先试纯内存三方合并（不碰主工作区文件），
        // 只有真正三方合并后仍有冲突的文件才留给价值筛查解算，绝不强写冲突到主工作区。
        match three_way_merge_target_trees(&root_canon, &wt, &main_head, tmp_dir, &t.task_id) {
            Ok((main_tree, merged_tree, conflict_files)) if conflict_files.is_empty() => {
                if let Some(delta) = compute_tree_delta_patch(&root_canon, &main_tree, &merged_tree) {
                    if delta.iter().all(|b| b.is_ascii_whitespace()) {
                        report.skipped_already.push(t.task_id.clone());
                        continue;
                    }
                    if let Ok(df) = write_private_tmp(tmp_dir, &format!("3way-delta-{}", t.task_id), &delta) {
                        let dp = df.to_string_lossy().to_string();
                        let check3 = git_output(&root_canon, &["apply", "--check", "--whitespace=nowarn", &dp]);
                        if matches!(check3, Ok(ref o) if o.status.success()) {
                            applied_ok = matches!(git_output(&root_canon, &["apply", "--whitespace=nowarn", &dp]), Ok(ref o) if o.status.success());
                        }
                        let _ = fs::remove_file(&df);
                    }
                    if applied_ok {
                        report.applied.push(t.task_id.clone());
                        report.three_way_merged.push(t.task_id.clone());
                        continue;
                    }
                    let changed = tree_diff_names(&root_canon, &main_tree, &merged_tree);
                    report.conflicted.push(ConflictedWorktree {
                        task_id: t.task_id.clone(),
                        branch: t.branch.clone(),
                        reason: "三方合并结果在落地瞬间遇主工作区并发改动无法干净套用（未强写主工作区，待自动解算）".into(),
                        conflict_files: changed,
                    });
                    continue;
                }
            }
            Ok((_, _, conflict_files)) if !conflict_files.is_empty() => {
                let n = conflict_files.len();
                report.conflicted.push(ConflictedWorktree {
                    task_id: t.task_id.clone(),
                    branch: t.branch.clone(),
                    reason: format!("三方合并后仍有 {n} 个文件存在内容重叠冲突，待价值筛查后自动解算"),
                    conflict_files,
                });
                continue;
            }
            _ => {}
        }

        report.conflicted.push(ConflictedWorktree {
            task_id: t.task_id.clone(),
            branch: t.branch.clone(),
            reason: "与主工作区已有改动重叠，纯文本补丁套用未通过且三方合并预检异常，已原子放弃未改动主工作区".into(),
            conflict_files: Vec::new(),
        });
    }

    // 口径透明：区分「本次新合入工作区未提交」「此前已在主工作区」「已由子会话直接提交进当前分支/内容已在 HEAD」；
    // 仅当主工作区此刻真有未提交改动时才提示「说『提交』我再自动提交」。
    let has_uncommitted = git_output(&root_canon, &["status", "--porcelain"])
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false);
    let head_short: String = main_head.chars().take(7).collect();
    report.summary = format_workspace_merge_summary(&report, has_uncommitted, &head_short);
    report
}

/// 只读判断 `wt` 的当前 HEAD commit 是否已是 `main_head` 的祖先（`git merge-base --is-ancestor`，对象库同仓共享）。
fn wt_head_is_ancestor(root: &Path, wt: &Path, main_head: &str) -> bool {
    let Ok(wt_head) = git_str(wt, &["rev-parse", "HEAD"]) else { return false; };
    if wt_head.is_empty() || main_head.is_empty() {
        return false;
    }
    git_output(root, &["merge-base", "--is-ancestor", &wt_head, main_head])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 纯函数：主工作区成果核对摘要（`has_uncommitted` 来自合并后真实 `git status --porcelain`）。
fn format_workspace_merge_summary(
    report: &WorkspaceMergeReport,
    has_uncommitted: bool,
    head_short: &str,
) -> String {
    let total = report.in_current_branch.len()
        + report.applied.len()
        + report.skipped_already.len()
        + report.skipped_empty.len()
        + report.conflicted.len();
    let mut s = format!(
        "主工作区成果核对（共核对 {total} 项，当前分支 HEAD {head_short}）：本次新合入 {} 项、此前已在主工作区 {} 项",
        report.applied.len(),
        report.skipped_already.len(),
    );
    if !report.in_current_branch.is_empty() {
        s.push_str(&format!(
            "、已由子会话直接提交进当前分支或内容已在 HEAD 中 {} 项",
            report.in_current_branch.len()
        ));
    }
    if !report.skipped_empty.is_empty() {
        s.push_str(&format!("、无文件改动 {} 项", report.skipped_empty.len()));
    }
    if !report.three_way_merged.is_empty() {
        s.push_str(&format!("（其中三方合并自动解重 {} 项）", report.three_way_merged.len()));
    }
    if !report.conflicted.is_empty() {
        let branches: Vec<String> = report
            .conflicted
            .iter()
            .take(3)
            .map(|c| c.branch.clone())
            .collect();
        s.push_str(&format!(
            "；{} 项的剩余差异与主工作区局部重叠未整体套用（其主体改动可能已在主工作区；原 worktree 保留未丢代码：{}）",
            report.conflicted.len(),
            branches.join("、")
        ));
    }
    if has_uncommitted {
        s.push_str("。主工作区有未提交改动，说「提交」我再自动提交");
    } else if !report.in_current_branch.is_empty() {
        s.push_str("。主工作区无未提交改动，相关成果已在当前分支中，无需再提交");
    } else {
        s.push_str("。主工作区当前无未提交改动");
    }
    s
}


fn commit_tree_snapshot(wt: &Path, tree: &str, parent: &str, msg: &str) -> Result<String, String> {
    let out = git_output(
        wt,
        &["-c", "user.name=FlowRouter", "-c", "user.email=collab@local", "commit-tree", tree, "-p", parent, "-m", msg],
    )?;
    if !out.status.success() {
        return Err(format!("创建快照 commit 失败：{}", truncate_chars(&String::from_utf8_lossy(&out.stderr), 120).0));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_merge_tree(root: &Path, ours_commit: &str, theirs_commit: &str) -> Result<(String, Vec<String>), String> {
    let out = git_output(root, &["merge-tree", "--write-tree", ours_commit, theirs_commit])?;
    if out.status.success() || out.status.code() == Some(1) {
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let mut lines = text.lines();
        let tree_oid = lines.next().unwrap_or("").trim().to_string();
        if tree_oid.is_empty() {
            return Err("git merge-tree 未返回树 OID".into());
        }
        let mut files: Vec<String> = Vec::new();
        for l in lines {
            if l.is_empty() {
                break;
            }
            if let Some((_, path)) = l.split_once('\t') {
                if !files.iter().any(|f| f == path) {
                    files.push(path.to_string());
                }
            }
        }
        return Ok((tree_oid, files));
    }
    Err(format!("git merge-tree 失败：{}", truncate_chars(&String::from_utf8_lossy(&out.stderr), 160).0))
}

fn compute_tree_delta_patch(root: &Path, base_tree: &str, target_tree: &str) -> Option<Vec<u8>> {
    let out = git_output(root, &["diff", "--binary", "--full-index", base_tree, target_tree]).ok()?;
    if !out.status.success() { return None; }
    Some(out.stdout)
}

fn tree_diff_names(root: &Path, base_tree: &str, target_tree: &str) -> Vec<String> {
    git_str(root, &["diff", "--name-only", base_tree, target_tree])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// 对目标 worktree 与主工作区当前实时状态做三方合并（纯内存 merge-tree，绝不写主工作区文件）。
/// 返回 `(main_tree, merged_tree, conflict_files)`。
fn three_way_merge_target_trees(root: &Path, wt: &Path, main_head: &str, tmp_dir: &Path, label: &str) -> Result<(String, String, Vec<String>), String> {
    let main_tree = snapshot_worktree_tree(root, tmp_dir, &format!("{label}-main"))?;
    let main_snap = commit_tree_snapshot(root, &main_tree, main_head, "chore(collab): main snapshot")?;
    let wt_tree = snapshot_worktree_tree(wt, tmp_dir, &format!("{label}-wt"))?;
    let wt_head = git_str(wt, &["rev-parse", "HEAD"])?;
    let wt_parent = git_str(wt, &["merge-base", &wt_head, main_head]).unwrap_or_else(|_| main_head.to_string());
    let wt_snap = commit_tree_snapshot(wt, &wt_tree, &wt_parent, "chore(collab): worker snapshot")?;
    let (merged_tree, conflict_files) = run_merge_tree(root, &main_snap, &wt_snap)?;
    Ok((main_tree, merged_tree, conflict_files))
}

/// 把目标 worktree 的全量二进制补丁（相对 merge-base 的完整改动 + 相对当前 main HEAD 的增量）备份到
/// `~/.nezha/backups/conflict-auto/...`（0600），逐文件校验字节数一致后才返回，供后续安全删除无用 worktree 兜底找回。
pub(crate) fn backup_worktree_patches_sync(root: &Path, targets: &[WorktreeTarget], tag: &str) -> Result<(PathBuf, Vec<(String, PathBuf)>), String> {
    let home = crate::platform::home_dir().ok_or_else(|| "找不到用户目录".to_string())?;
    let safe_tag: String = tag.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let stamp = format!("{}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), chrono::Local::now().timestamp_millis());
    let dir = home.join(".nezha").join("backups").join("conflict-auto").join(format!("{stamp}-{safe_tag}"));
    ensure_private_dir(&dir)?;
    let tmp = prepare_tmp_dir()?;
    let main_head = git_str(root, &["rev-parse", "HEAD"]).unwrap_or_default();
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for t in targets {
        let Ok(wt) = t.worktree_path.canonicalize() else { continue };
        if !wt.is_dir() || wt == root { continue; }
        let base = if !main_head.is_empty() {
            git_str(&wt, &["merge-base", "HEAD", &main_head]).unwrap_or_else(|_| main_head.clone())
        } else {
            git_str(&wt, &["rev-parse", "HEAD"]).unwrap_or_default()
        };
        let patch = build_worktree_patch_with_temp_index(&wt, &base, &tmp, &t.task_id).unwrap_or_default();
        let safe_id: String = t.task_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
        let p = dir.join(format!("{safe_id}.patch"));
        fs::write(&p, &patch).map_err(|e| format!("写备份补丁失败 {}：{e}", p.display()))?;
        ensure_private_file(&p)?;
        let written = fs::metadata(&p).map_err(|e| format!("校验备份文件失败：{e}"))?.len();
        if written != patch.len() as u64 {
            return Err(format!("备份补丁字节数不一致（{} vs {}），拒绝继续后续清理", written, patch.len()));
        }
        out.push((t.task_id.clone(), p));
    }
    Ok((dir, out))
}

fn contains_conflict_marker_line(raw: &str) -> bool {
    raw.lines().any(|l| l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> ") || l == "=======")
}

fn collect_marker_files(root: &Path, tree_a: &str, tree_b: &str, wt_for_files: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for rel in tree_diff_names(root, tree_a, tree_b) {
        let p = wt_for_files.join(&rel);
        let Ok(meta) = fs::metadata(&p) else { continue };
        if !meta.is_file() || meta.len() > 2 * 1024 * 1024 { continue; }
        if let Ok(txt) = fs::read_to_string(&p) {
            if contains_conflict_marker_line(&txt) {
                out.push(rel);
            }
        }
    }
    out
}

fn cleanup_resolve_worktree_sync(root: &Path, resolve_path: &Path, branch: &str) {
    let rp = resolve_path.to_string_lossy().to_string();
    let _ = git_output(root, &["worktree", "remove", "--force", &rp]);
    let _ = git_output(root, &["worktree", "prune"]);
    if branch.starts_with("nezha/collab-resolve-") {
        let _ = git_output(root, &["branch", "-D", branch]);
    }
}

/// 纯同步核心：准备隔离冲突处理工作区（以主工作区实时快照为基点，把仍冲突的来源做三方合并并保留冲突现场到此隔离目录），
/// 同时先备份所有相关 worktree 补丁到 `~/.nezha/backups/conflict-auto/`。主工作区文件与 HEAD 完全不动。
pub(crate) fn prepare_conflict_resolve_sync(
    project_root: &Path,
    run_id: &str,
    merge_targets: &[WorktreeTarget],
    backup_targets: &[WorktreeTarget],
) -> Result<ConflictResolvePlan, String> {
    crate::autonomy::store::validate_id_component(run_id)?;
    let root = project_root.canonicalize().map_err(|e| format!("项目目录无效：{e}"))?;
    let tmp = prepare_tmp_dir()?;
    let (backup_dir, _) = backup_worktree_patches_sync(&root, backup_targets, &format!("pre-{run_id}"))?;

    let main_head = git_str(&root, &["rev-parse", "HEAD"])?;
    let base_tree = snapshot_worktree_tree(&root, &tmp, "prep-base")?;
    let base_commit = commit_tree_snapshot(&root, &base_tree, &main_head, "chore(collab): conflict-resolve base")?;

    let suffix: String = run_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(16).collect();
    let suffix = if suffix.is_empty() { "run".to_string() } else { suffix };
    let branch = format!("nezha/collab-resolve-{suffix}");
    let resolve_dir = root.join(".nezha").join("worktrees").join(format!("resolve-{suffix}"));
    let wt_root = root.join(".nezha").join("worktrees");
    ensure_private_dir(&wt_root)?;

    // 清理同 run 残留的上一轮临时冲突处理目录（仅允许在 .nezha/worktrees/resolve-* 内操作）
    if resolve_dir.exists() {
        cleanup_resolve_worktree_sync(&root, &resolve_dir, &branch);
        if resolve_dir.exists() {
            return Err("上一轮临时冲突处理目录无法移除，已停止准备".into());
        }
    }
    if branch_still_exists(&root, &branch) {
        let _ = git_output(&root, &["branch", "-D", &branch]);
    }

    let add = git_output(&root, &["worktree", "add", "-b", &branch, &resolve_dir.to_string_lossy(), &base_commit])?;
    if !add.status.success() {
        return Err(format!("创建临时冲突处理目录失败：{}", truncate_chars(&String::from_utf8_lossy(&add.stderr), 200).0));
    }

    let mut any_merge_ran = false;
    for (idx, mt) in merge_targets.iter().enumerate() {
        let Ok(wt) = mt.worktree_path.canonicalize() else { continue };
        if !wt.is_dir() || !same_git_common_dir(&root, &wt) { continue; }
        let wt_tree = snapshot_worktree_tree(&wt, &tmp, &format!("merge-src-{}", mt.task_id))?;
        let wt_head = git_str(&wt, &["rev-parse", "HEAD"])?;
        let wt_parent = git_str(&wt, &["merge-base", &wt_head, &main_head]).unwrap_or_else(|_| main_head.clone());
        let wt_snap = commit_tree_snapshot(&wt, &wt_tree, &wt_parent, "chore(collab): source snapshot")?;
        if !any_merge_ran {
            any_merge_ran = true;
        } else {
            // 后续来源继续 merge 前先把上一轮结果固化为检查点 commit（不 commit 到主分支，只在本临时分支内）
            let _ = git_output(&resolve_dir, &["add", "-A"]);
            let c = git_output(&resolve_dir, &["-c", "user.name=FlowRouter", "-c", "user.email=collab@local", "commit", "--no-verify", "--allow-empty", "-m", "chore(collab): resolve checkpoint"])?;
            if !c.status.success() {
                cleanup_resolve_worktree_sync(&root, &resolve_dir, &branch);
                return Err("写入临时冲突检查点失败".into());
            }
        }
        let m = git_output(
            &resolve_dir,
            &["merge", "--no-commit", "--no-ff", "--no-verify", "-m", &format!("merge source {idx}"), &wt_snap],
        )?;
        // exit 0 干净合并；exit 1 冲突留给价值筛查；其他错误（如已有 MERGE_HEAD）记录但不中断
        if !m.status.success() && m.status.code() != Some(1) {
            let _ = git_output(&resolve_dir, &["merge", "--abort"]);
            return Err(format!("合入来源 {} 到冲突处理目录失败：{}", mt.task_id, truncate_chars(&String::from_utf8_lossy(&m.stderr), 160).0));
        }
        let _ = mt.task_id.clone();
    }

    let cur_tree = snapshot_worktree_tree(&resolve_dir, &tmp, "prep-cur")?;
    let mut conflict_files = collect_marker_files(&root, &base_tree, &cur_tree, &resolve_dir);
    // 同时补充 git 未合并索引项（即使工作区文本暂无标记也纳入清单）
    if let Ok(u) = git_str(&resolve_dir, &["diff", "--name-only", "--diff-filter=U"]) {
        for f in u.lines().map(str::trim).filter(|s| !s.is_empty()) {
            if !conflict_files.iter().any(|x| x == f) {
                conflict_files.push(f.to_string());
            }
        }
    }

    let summary = if conflict_files.is_empty() {
        format!("三方合并已自动消解全部冲突（无需 LLM 介入），准备直接落地到主工作区（临时目录 {}）", resolve_dir.display())
    } else {
        format!("已把剩余 {} 个冲突文件三方合并到独立冲突处理目录 {} 待价值筛查解算；原始补丁已全量备份到 {}", conflict_files.len(), resolve_dir.display(), backup_dir.display())
    };

    Ok(ConflictResolvePlan {
        resolve_path: resolve_dir.to_string_lossy().to_string(),
        branch,
        base_commit,
        conflict_files,
        backup_dir: backup_dir.to_string_lossy().to_string(),
        summary,
    })
}

/// 验证命令执行（输出重定向到临时文件防管道 64KB 缓冲死锁，120s 超时终止，绝不死等）。
fn run_verify_command_in(wt: &Path, cmd: &str, timeout_secs: u64) -> Result<(), String> {
    let tmp = prepare_tmp_dir()?;
    let out_f = write_private_tmp(&tmp, "verify-out", b"")?;
    let err_f = write_private_tmp(&tmp, "verify-err", b"")?;
    let r = (|| -> Result<(), String> {
        let so = fs::File::create(&out_f).map_err(|e| e.to_string())?;
        let se = fs::File::create(&err_f).map_err(|e| e.to_string())?;
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(wt)
            .stdin(Stdio::null())
            .stdout(Stdio::from(so))
            .stderr(Stdio::from(se))
            .spawn()
            .map_err(|e| format!("启动验证命令失败：{e}"))?;
        let start = std::time::Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() { return Ok(()); }
                    let err_txt = fs::read_to_string(&err_f).unwrap_or_default();
                    let out_txt = fs::read_to_string(&out_f).unwrap_or_default();
                    let tail = if err_txt.trim().is_empty() { out_txt } else { format!("{err_txt}\n{out_txt}") };
                    return Err(format!("验证命令退出码 {}：{}", status.code().unwrap_or(-1), truncate_chars(tail.trim(), 240).0));
                }
                Ok(None) => {
                    if start.elapsed() >= std::time::Duration::from_secs(timeout_secs) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("验证命令超过 {timeout_secs}s 未完成已终止（未写入主工作区）"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                Err(e) => return Err(format!("读取验证命令状态失败：{e}")),
            }
        }
    })();
    let _ = fs::remove_file(&out_f);
    let _ = fs::remove_file(&err_f);
    r
}

/// 纯同步核心：校验临时冲突处理目录（路径围栏 + 无冲突标记 + 可选验证命令）通过后，把解算净差异原子落地主工作区
/// （不 commit、不动主 HEAD；冲突标记或验证失败绝不写主工作区）。落地成功后清理本临时冲突目录（内容已落地且已备份）。
pub(crate) fn finalize_conflict_resolve_sync(
    project_root: &Path,
    resolve_path: &Path,
    base_commit: &str,
    verify_command: Option<&str>,
    allow_verify: bool,
) -> Result<ConflictFinalizeReport, String> {
    let root = project_root.canonicalize().map_err(|e| format!("项目目录无效：{e}"))?;
    let rp_canon = resolve_path.canonicalize().map_err(|e| format!("冲突处理目录不存在：{e}"))?;
    let wt_root = root.join(".nezha").join("worktrees");
    let wt_root_canon = wt_root.canonicalize().map_err(|e| format!("worktrees 根目录无效：{e}"))?;
    let dir_name_ok = rp_canon.file_name().and_then(|s| s.to_str()).map(|s| s.starts_with("resolve-")).unwrap_or(false);
    if !rp_canon.starts_with(&wt_root_canon) || rp_canon == wt_root_canon || !dir_name_ok {
        return Err("拒绝处理非 .nezha/worktrees/resolve-* 路径".into());
    }
    let branch = git_str(&rp_canon, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();

    let base_tree = git_str(&root, &["rev-parse", &format!("{base_commit}^{{tree}}")])?;
    let tmp = prepare_tmp_dir()?;
    let resolve_tree = snapshot_worktree_tree(&rp_canon, &tmp, "finalize-tree")?;

    let markers = collect_marker_files(&root, &base_tree, &resolve_tree, &rp_canon);
    if !markers.is_empty() {
        return Ok(ConflictFinalizeReport {
            ok: false,
            landed_files: Vec::new(),
            summary: String::new(),
            reason: Some(format!("仍有未清干净的冲突标记（未写入主工作区）：{}", markers.into_iter().take(8).collect::<Vec<_>>().join("、"))),
        });
    }

    if allow_verify {
        if let Some(cmd) = verify_command.map(str::trim).filter(|s| !s.is_empty()) {
            if let Err(e) = run_verify_command_in(&rp_canon, cmd, 120) {
                return Ok(ConflictFinalizeReport {
                    ok: false,
                    landed_files: Vec::new(),
                    summary: String::new(),
                    reason: Some(format!("解算结果验证未通过（未写入主工作区）：{e}")),
                });
            }
        }
    }

    let delta = compute_tree_delta_patch(&root, &base_tree, &resolve_tree).unwrap_or_default();
    if delta.iter().all(|b| b.is_ascii_whitespace()) {
        cleanup_resolve_worktree_sync(&root, &rp_canon, &branch);
        return Ok(ConflictFinalizeReport {
            ok: true,
            landed_files: Vec::new(),
            summary: "冲突经价值筛查解算后无剩余差异需写入主工作区（有效部分已在主工作区，没用的部分已舍弃；冲突处理目录已清理）".into(),
            reason: None,
        });
    }

    let landed = tree_diff_names(&root, &base_tree, &resolve_tree);
    // 把最终解算补丁也持久备份到 ~/.nezha/backups/conflict-auto/，供审计找回
    let home = crate::platform::home_dir().ok_or_else(|| "找不到用户目录".to_string())?;
    let bdir = home.join(".nezha").join("backups").join("conflict-auto");
    ensure_private_dir(&bdir)?;
    let ts = chrono::Local::now().timestamp_millis();
    let persist_patch = bdir.join(format!("resolved-delta-{ts}.patch"));
    fs::write(&persist_patch, &delta).map_err(|e| format!("写解算补丁备份失败：{e}"))?;
    ensure_private_file(&persist_patch)?;

    let df = write_private_tmp(&tmp, "resolved-apply", &delta)?;
    let dp = df.to_string_lossy().to_string();
    let check = git_output(&root, &["apply", "--check", "--whitespace=nowarn", &dp]);
    let mut applied = false;
    if matches!(check, Ok(ref o) if o.status.success()) {
        applied = matches!(git_output(&root, &["apply", "--whitespace=nowarn", &dp]), Ok(ref o) if o.status.success());
    }
    let _ = fs::remove_file(&df);

    if applied {
        cleanup_resolve_worktree_sync(&root, &rp_canon, &branch);
        return Ok(ConflictFinalizeReport {
            ok: true,
            summary: format!("剩余冲突已按价值筛查自动解算并合入主工作区（不 commit，主 HEAD 不变）：更新 {} 个文件；解算补丁备份于 {}", landed.len(), persist_patch.display()),
            landed_files: landed,
            reason: None,
        });
    }

    // 幂等：若目标差异反向预检通过说明主工作区已经包含同样内容
    let df2 = write_private_tmp(&tmp, "resolved-rev", &delta)?;
    let dp2 = df2.to_string_lossy().to_string();
    let rev_ok = matches!(git_output(&root, &["apply", "--check", "--reverse", "--whitespace=nowarn", &dp2]), Ok(ref o) if o.status.success());
    let _ = fs::remove_file(&df2);
    if rev_ok {
        cleanup_resolve_worktree_sync(&root, &rp_canon, &branch);
        return Ok(ConflictFinalizeReport {
            ok: true,
            landed_files: landed,
            summary: "解算后的改动此前已同步在主工作区（幂等核对一致，未重复写入；冲突处理目录已清理）".into(),
            reason: None,
        });
    }

    Ok(ConflictFinalizeReport {
        ok: false,
        landed_files: Vec::new(),
        summary: String::new(),
        reason: Some(format!("主工作区同期又有文件改动导致解算结果无法干净套用（未强写主工作区，解算结果保留在 {} 待再解一轮）", rp_canon.display())),
    })
}

/// 清理与 `new_head` 内容完全一致、无未跟踪非忽略文件的 worktree（内容一致才删，绝不丢代码）。
pub(crate) fn cleanup_identical_worktrees_sync(
    project_root: &Path,
    targets: &[WorktreeTarget],
    new_head: &str,
) -> Vec<String> {
    let mut removed = Vec::new();
    let Ok(root_canon) = project_root.canonicalize() else { return removed };
    let main_branch = git_str(&root_canon, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();

    for t in targets {
        if t.branch.trim().is_empty() || t.branch == main_branch || matches!(t.branch.as_str(), "main" | "master" | "HEAD") {
            continue;
        }
        let Ok(wt) = t.worktree_path.canonicalize() else { continue };
        if wt == root_canon || !same_git_common_dir(&root_canon, &wt) {
            continue;
        }
        // 工作树（含已跟踪与 intent-to-add 文件）与新 HEAD 完全一致 + 无未跟踪非忽略文件
        let clean_tracked = matches!(git_output(&wt, &["diff", "--quiet", new_head]), Ok(ref o) if o.status.success());
        let untracked = git_str(&wt, &["ls-files", "--others", "--exclude-standard"]).unwrap_or_else(|_| "nonempty".to_string());
        if !clean_tracked || !untracked.is_empty() {
            continue;
        }
        let wt_arg = wt.to_string_lossy().to_string();
        let rm_ok = matches!(git_output(&root_canon, &["worktree", "remove", "--force", &wt_arg]), Ok(ref o) if o.status.success());
        if !rm_ok {
            continue;
        }
        let branch_ok = matches!(git_output(&root_canon, &["branch", "-D", &t.branch]), Ok(ref o) if o.status.success());
        if branch_ok || !branch_still_exists(&root_canon, &t.branch) {
            removed.push(t.task_id.clone());
        }
    }
    removed
}

fn branch_still_exists(repo: &Path, branch: &str) -> bool {
    git_output(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).map(|o| o.status.success()).unwrap_or(false)
}

fn sanitize_commit_message(raw: &str) -> Option<String> {
    let first = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let cleaned = first.trim_matches(|c| matches!(c, '"' | '\'' | '`' | '“' | '”')).trim();
    if cleaned.is_empty() || cleaned.starts_with('-') || cleaned.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(truncate_chars(cleaned, 72).0)
}

fn load_project_and_targets(project_id: &str, task_ids: Option<Vec<String>>, all_for_commit: bool) -> Result<(PathBuf, String, Vec<WorktreeTarget>), String> {
    let proj = crate::storage::load_projects()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.id == project_id)
        .ok_or_else(|| "找不到目标项目".to_string())?;
    let tasks = crate::storage::load_project_tasks(project_id.to_string()).map_err(|e| e.to_string())?;
    let filter_ids: Option<BTreeSet<String>> = task_ids.map(|ids| ids.into_iter().collect());
    let mut targets: Vec<WorktreeTarget> = Vec::new();
    for t in tasks {
        let Some(wt_path) = t.worktree_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) else { continue };
        if t.worktree_discarded == Some(true) {
            continue;
        }
        let Some(ids) = filter_ids.as_ref() else {
            if !all_for_commit {
                continue;
            }
            targets.push(WorktreeTarget { task_id: t.id.clone(), worktree_path: PathBuf::from(wt_path), branch: t.worktree_branch.clone().unwrap_or_default() });
            continue;
        };
        if !ids.contains(&t.id) {
            continue;
        }
        targets.push(WorktreeTarget { task_id: t.id.clone(), worktree_path: PathBuf::from(wt_path), branch: t.worktree_branch.clone().unwrap_or_default() });
    }
    Ok((PathBuf::from(&proj.path), proj.path, targets))
}

#[tauri::command]
pub async fn worktree_merge_to_workspace(project_id: String, task_ids: Option<Vec<String>>) -> Result<WorkspaceMergeReport, String> {
    tokio::task::spawn_blocking(move || {
        let (root, _, targets) = load_project_and_targets(&project_id, task_ids, false)?;
        let tmp = prepare_tmp_dir()?;
        Ok(merge_worktrees_to_main_sync(&root, &targets, &tmp))
    })
    .await
    .map_err(|e| format!("合并任务异常：{e}"))?
}

fn load_conflict_backup_targets(project_id: &str, task_ids: &[String], integration_path: Option<&str>) -> Result<(PathBuf, Vec<WorktreeTarget>, Vec<WorktreeTarget>), String> {
    let (root, _, worker_targets) = load_project_and_targets(project_id, Some(task_ids.to_vec()), false)?;
    let mut merge_targets: Vec<WorktreeTarget> = Vec::new();
    let mut backup_targets: Vec<WorktreeTarget> = worker_targets.clone();
    if let Some(ip) = integration_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(ip);
        let wt_root = root.join(".nezha").join("worktrees");
        if let (Ok(pc), Ok(wc)) = (p.canonicalize(), wt_root.canonicalize()) {
            if pc.starts_with(&wc) && pc != wc && pc.is_dir() {
                merge_targets.push(WorktreeTarget {
                    task_id: format!("integration-{}", run_suffix_tag(ip)),
                    worktree_path: pc,
                    branch: git_str(&p, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default(),
                });
            }
        }
    }
    if merge_targets.is_empty() {
        merge_targets = worker_targets.clone();
    } else if let Some(ibr) = integration_path {
        backup_targets.push(WorktreeTarget {
            task_id: format!("integration-backup-{}", run_suffix_tag(ibr)),
            worktree_path: PathBuf::from(ibr),
            branch: "integration".into(),
        });
    }
    Ok((root, merge_targets, backup_targets))
}

fn run_suffix_tag(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).take(12).collect()
}

#[tauri::command]
pub async fn worktree_prepare_conflict_resolve(
    project_id: String,
    run_id: String,
    task_ids: Vec<String>,
    integration_path: Option<String>,
) -> Result<ConflictResolvePlan, String> {
    tokio::task::spawn_blocking(move || {
        let (root, merge_targets, backup_targets) = load_conflict_backup_targets(&project_id, &task_ids, integration_path.as_deref())?;
        prepare_conflict_resolve_sync(&root, &run_id, &merge_targets, &backup_targets)
    })
    .await
    .map_err(|e| format!("准备冲突解算任务异常：{e}"))?
}

#[tauri::command]
pub async fn worktree_finalize_conflict_resolve(
    project_id: String,
    run_id: String,
    resolve_path: String,
    base_commit: String,
    verify_command: Option<String>,
    allow_verify: bool,
) -> Result<ConflictFinalizeReport, String> {
    let proj = crate::storage::load_projects()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.id == project_id)
        .ok_or_else(|| "找不到目标项目".to_string())?;
    tokio::task::spawn_blocking(move || {
        // run_id 仅用于审计对齐（保持参数与 runner 调用一致），安全围栏在 core 内按目录名与路径根校验
        let _ = run_id;
        finalize_conflict_resolve_sync(&PathBuf::from(proj.path), Path::new(&resolve_path), &base_commit, verify_command.as_deref(), allow_verify)
    })
    .await
    .map_err(|e| format!("冲突解算落地任务异常：{e}"))?
}

#[tauri::command]
pub async fn worktree_backup_patches_for_cleanup(
    project_id: String,
    task_ids: Vec<String>,
) -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(move || {
        let (root, _, targets) = load_project_and_targets(&project_id, Some(task_ids), false)?;
        let (dir, items) = backup_worktree_patches_sync(&root, &targets, "pre-cleanup")?;
        // 返回每个 taskId 对应的已校验补丁文件路径（只认本备份目录下的 .patch）
        let mut paths = Vec::new();
        for (_tid, p) in items {
            if let Ok(c) = p.canonicalize() {
                if c.starts_with(&dir) && c.extension().and_then(|s| s.to_str()) == Some("patch") {
                    if let Some(s) = c.to_str() { paths.push(s.to_string()); }
                }
            }
        }
        Ok(paths)
    })
    .await
    .map_err(|e| format!("备份补丁任务异常：{e}"))?
}

#[tauri::command]
pub async fn worktree_commit_and_merge(
    project_id: String,
    task_ids: Option<Vec<String>>,
    message: Option<String>,
) -> Result<CommitMergeReport, String> {
    let (root, project_path_str, targets) = load_project_and_targets(&project_id, task_ids, true)?;

    // 1) 先把尚未合入的 worktree 补丁原子合入主工作区 + git add -A 准备暂存，取 diff --stat 供写 message
    let (merge_summary, has_staged, diff_stat, conflicted_count, already_merged) = tokio::task::spawn_blocking({
        let root = root.clone();
        let targets = targets.clone();
        move || -> Result<(String, bool, String, usize, bool), String> {
            let tmp = prepare_tmp_dir()?;
            let m = merge_worktrees_to_main_sync(&root, &targets, &tmp);
            let add = git_output(&root, &["add", "-A"])?;
            if !add.status.success() {
                return Err("git add -A 失败".to_string());
            }
            let has_staged = !matches!(git_output(&root, &["diff", "--cached", "--quiet"]), Ok(ref o) if o.status.success());
            let stat = git_str(&root, &["diff", "--cached", "--stat"]).unwrap_or_default();
            let already_merged = !m.applied.is_empty() || !m.skipped_already.is_empty();
            Ok((m.summary, has_staged, truncate_chars(&stat, 3000).0, m.conflicted.len(), already_merged))
        }
    })
    .await
    .map_err(|e| format!("准备提交异常：{e}"))??;

    if !has_staged {
        let summary = if already_merged {
            "工作区改动已就绪（当前内容已包含主分支，无新增差异可提交）".to_string()
        } else {
            "当前工作区没有需要提交的改动".to_string()
        };
        return Ok(CommitMergeReport {
            committed: false,
            commit_hash: None,
            message: String::new(),
            merged_summary: merge_summary.clone(),
            removed_task_ids: Vec::new(),
            summary: format!("{summary}。{merge_summary}"),
        });
    }

    // 2) commit message：用户显式给定 > fast 档模型总结 > 确定性中文回落
    let user_msg = message.as_deref().and_then(sanitize_commit_message);
    let commit_msg = if let Some(m) = user_msg {
        m
    } else {
        let f = crate::model_provider::load_models_internal();
        let model_arg = crate::model_provider::cli_arg_for_model_id(&f.policy.tiers.fast, &f.profiles);
        let opts = crate::agent_assist::HeadlessAssistOpts {
            agent: "claude".to_string(),
            project_path: project_path_str,
            prompt: format!(
                "根据以下已暂存改动统计写一句简洁中文 git commit message（可用 feat:/fix:/refactor:/chore: 前缀，单行不超过 60 字，不要引号、不要解释、不要多行，直接输出 message 正文）。\n\n改动统计：\n{diff_stat}"
            ),
            model: model_arg,
            timeout: std::time::Duration::from_secs(25),
            json_schema: None,
            output_json: false,
            max_budget_usd: Some(0.2),
        };
        let generated = crate::agent_assist::run_headless_assist(opts).await.ok().filter(|o| !o.is_error).and_then(|o| sanitize_commit_message(&o.text));
        generated.unwrap_or_else(|| "chore: 自动提交工作台合并改动".to_string())
    };

    // 3) 写临时 message 文件并 git commit -F（尊重仓库 hooks），随后清理内容已完全一致进入新 HEAD 的 worktree
    let msg_inside = commit_msg.clone();
    let (commit_hash, short_hash, removed_task_ids) = tokio::task::spawn_blocking(move || -> Result<(String, String, Vec<String>), String> {
        let tmp = prepare_tmp_dir()?;
        let add = git_output(&root, &["add", "-A"])?;
        if !add.status.success() {
            return Err("提交前 git add 失败".to_string());
        }
        let msg_file = write_private_tmp(&tmp, &format!("msg-{}", sha256_hex(msg_inside.as_bytes())), msg_inside.as_bytes())?;
        let mf_str = msg_file.to_string_lossy().to_string();
        let commit_out = git_output(&root, &["commit", "-F", &mf_str])?;
        let _ = fs::remove_file(&msg_file);
        if !commit_out.status.success() {
            let stderr = String::from_utf8_lossy(&commit_out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&commit_out.stdout).trim().to_string();
            return Err(truncate_chars(&format!("git commit 未成功（已保留暂存改动，未强推）：{stderr}{stdout}"), 300).0);
        }
        let full_hash = git_str(&root, &["rev-parse", "HEAD"])?;
        let short = git_str(&root, &["rev-parse", "--short", "HEAD"]).unwrap_or_else(|_| full_hash[..7.min(full_hash.len())].to_string());
        let removed = cleanup_identical_worktrees_sync(&root, &targets, &full_hash);
        Ok((full_hash, short, removed))
    })
    .await
    .map_err(|e| format!("提交任务异常：{e}"))??;

    let mut summary = format!("已自动提交到主分支（{short_hash}）：「{commit_msg}」，工作区合并已完成");
    if !removed_task_ids.is_empty() {
        summary.push_str(&format!("，已安全清理 {} 个内容完全一致的 worktree", removed_task_ids.len()));
    }
    if conflicted_count > 0 {
        summary.push_str(&format!("；另有 {} 个重叠冲突 worktree 已保留在原目录未丢弃", conflicted_count));
    }
    Ok(CommitMergeReport {
        committed: true,
        commit_hash: Some(commit_hash),
        message: commit_msg,
        merged_summary: merge_summary,
        removed_task_ids,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autonomy::store::test_support::temp_dir;
    use std::process::Output as ProcOutput;

    fn test_git(cwd: &Path, args: &[&str]) -> ProcOutput {
        let mut c = Command::new("git");
        c.args(args).current_dir(cwd).stdin(Stdio::null());
        // 测试隔离全局 git 配置（防用户全局 hooksPath / GPG 签名干扰），生产路径不走这里
        c.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
        c.output().unwrap()
    }

    fn ok_git(cwd: &Path, args: &[&str]) {
        let out = test_git(cwd, args);
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    }

    fn init_repo(root: &Path) {
        fs::create_dir_all(root).unwrap();
        ok_git(root, &["init"]);
        ok_git(root, &["checkout", "-B", "main"]);
        ok_git(root, &["config", "user.email", "test@example.com"]);
        ok_git(root, &["config", "user.name", "Test User"]);
        ok_git(root, &["config", "commit.gpgsign", "false"]);
        ok_git(root, &["config", "core.hooksPath", "/dev/null"]);
        fs::write(root.join("a.txt"), "line1\nline2\nline3\n").unwrap();
        ok_git(root, &["add", "."]);
        ok_git(root, &["commit", "-m", "init"]);
    }

    fn make_worktree(repo: &Path, branch: &str) -> PathBuf {
        let wt = repo.parent().unwrap().join(format!("wt-{branch}"));
        ok_git(repo, &["worktree", "add", "-b", branch, &wt.to_string_lossy(), "HEAD"]);
        ok_git(&wt, &["config", "user.email", "test@example.com"]);
        ok_git(&wt, &["config", "user.name", "Test User"]);
        wt
    }

    #[test]
    fn merge_does_not_pollute_worker_real_index_with_intent_to_add() {
        let tmp = temp_dir("wt-merge-no-ita");
        let repo = tmp.path.join("repo");
        init_repo(&repo);
        let tmp_dir = tmp.path.join("priv-tmp");
        let wt = make_worktree(&repo, "feat-clean-index");
        fs::write(wt.join("brand_new_uncommitted.txt"), "brand new content in patch\n").unwrap();
        let status_before = String::from_utf8(test_git(&wt, &["status", "--porcelain"]).stdout).unwrap();

        let targets = vec![WorktreeTarget {
            task_id: "w-clean".into(),
            worktree_path: wt.clone(),
            branch: "feat-clean-index".into(),
        }];
        let report = merge_worktrees_to_main_sync(&repo, &targets, &tmp_dir);
        assert_eq!(report.applied, vec!["w-clean".to_string()], "新文件补丁必须完整合入主工作区：{}", report.summary);
        assert!(repo.join("brand_new_uncommitted.txt").exists(), "主工作区应包含未跟踪新文件");

        let stage_after = String::from_utf8(test_git(&wt, &["ls-files", "--stage"]).stdout).unwrap();
        assert!(
            !stage_after.contains("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"),
            "worker 真实 index 绝不能残留 intent-to-add 空 blob 占位：{stage_after}"
        );
        let status_after = String::from_utf8(test_git(&wt, &["status", "--porcelain"]).stdout).unwrap();
        assert_eq!(status_before, status_after, "worker worktree 的 git status 在合并前后必须完全一致（不受索引污染）");
    }

    #[test]
    fn merge_to_workspace_keeps_main_head_unchanged_includes_new_files_and_is_idempotent() {
        let tmp = temp_dir("wt-merge-ok");
        let repo = tmp.path.join("repo");
        init_repo(&repo);
        let tmp_dir = tmp.path.join("priv-tmp");

        let wt1 = make_worktree(&repo, "feat-a");
        fs::write(wt1.join("b_new.txt"), "new file from worker 1\n").unwrap();
        fs::write(wt1.join("a.txt"), "line1\nline2 edited by w1\nline3\n").unwrap();
        // Worker 在分支内 commit 一部分，再留未 commit 一部分
        ok_git(&wt1, &["add", "b_new.txt", "a.txt"]);
        ok_git(&wt1, &["commit", "-m", "worker1 change"]);
        fs::write(wt1.join("c_uncommitted.txt"), "uncommitted in worktree\n").unwrap();

        let wt2 = make_worktree(&repo, "feat-b");
        fs::write(wt2.join("z_only.txt"), "only worker2 touches this\n").unwrap();

        let head_before = git_str(&repo, &["rev-parse", "HEAD"]).unwrap();
        let targets = vec![
            WorktreeTarget { task_id: "t1".into(), worktree_path: wt1.clone(), branch: "feat-a".into() },
            WorktreeTarget { task_id: "t2".into(), worktree_path: wt2.clone(), branch: "feat-b".into() },
        ];
        let r1 = merge_worktrees_to_main_sync(&repo, &targets, &tmp_dir);
        assert_eq!(r1.applied.len(), 2, "both disjoint worktrees applied: {r1:?}");
        assert!(r1.conflicted.is_empty());
        assert_eq!(git_str(&repo, &["rev-parse", "HEAD"]).unwrap(), head_before, "main HEAD must NOT move");
        assert_eq!(fs::read_to_string(repo.join("b_new.txt")).unwrap(), "new file from worker 1\n");
        assert_eq!(fs::read_to_string(repo.join("c_uncommitted.txt")).unwrap(), "uncommitted in worktree\n");
        assert_eq!(fs::read_to_string(repo.join("z_only.txt")).unwrap(), "only worker2 touches this\n");

        // 幂等：再跑一次不重复应用，全部归入 skipped_already，文案必须说清「此前已在主工作区」而非让人误解什么都没合
        let r2 = merge_worktrees_to_main_sync(&repo, &targets, &tmp_dir);
        assert_eq!(r2.applied.len(), 0);
        assert_eq!(r2.skipped_already.len(), 2);
        assert!(r2.summary.contains("本次新合入 0 项、此前已在主工作区 2 项"), "幂等摘要文案必须透明：{}", r2.summary);
        assert!(r1.summary.contains("本次新合入 2 项、此前已在主工作区 0 项"));
        assert_eq!(git_str(&repo, &["rev-parse", "HEAD"]).unwrap(), head_before);
    }

    #[test]
    fn conflicting_patch_is_atomic_failure_and_preserves_other_merges() {
        let tmp = temp_dir("wt-merge-conflict");
        let repo = tmp.path.join("repo");
        init_repo(&repo);
        let tmp_dir = tmp.path.join("priv-tmp");

        let wt1 = make_worktree(&repo, "feat-clean");
        fs::write(wt1.join("clean_new.txt"), "clean addition\n").unwrap();

        let wt2 = make_worktree(&repo, "feat-conflict");
        fs::write(wt2.join("a.txt"), "line1\nCONFLICTING LINE\nline3\n").unwrap();

        // 主工作区同时有本地未提交改动改同一行 a.txt
        fs::write(repo.join("a.txt"), "line1\nLOCAL USER EDIT\nline3\n").unwrap();

        let head_before = git_str(&repo, &["rev-parse", "HEAD"]).unwrap();
        let targets = vec![
            WorktreeTarget { task_id: "t2".into(), worktree_path: wt2, branch: "feat-conflict".into() },
            WorktreeTarget { task_id: "t1".into(), worktree_path: wt1, branch: "feat-clean".into() },
        ];
        let r = merge_worktrees_to_main_sync(&repo, &targets, &tmp_dir);
        assert_eq!(r.applied, vec!["t1".to_string()]);
        assert_eq!(r.conflicted.len(), 1);
        assert_eq!(r.conflicted[0].task_id, "t2");
        assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "line1\nLOCAL USER EDIT\nline3\n", "conflicting patch must not partially overwrite user edit");
        assert_eq!(fs::read_to_string(repo.join("clean_new.txt")).unwrap(), "clean addition\n");
        assert_eq!(git_str(&repo, &["rev-parse", "HEAD"]).unwrap(), head_before);

        // 清理守卫：冲突 worktree 内容与新 HEAD 不同，绝不能被清理
        let removed = cleanup_identical_worktrees_sync(&repo, &targets, &head_before);
        assert!(removed.is_empty(), "worktree with content not in HEAD must never be removed");
    }

    #[test]
    fn commit_and_cleanup_only_removes_content_identical_worktrees() {
        let tmp = temp_dir("wt-commit-clean");
        let repo = tmp.path.join("repo");
        init_repo(&repo);
        let tmp_dir = tmp.path.join("priv-tmp");

        let wt = make_worktree(&repo, "feat-commit-me");
        fs::write(wt.join("feature.txt"), "complete feature\n").unwrap();
        ok_git(&wt, &["add", "feature.txt"]);
        ok_git(&wt, &["commit", "-m", "worker commit"]);

        let targets = vec![WorktreeTarget { task_id: "t1".into(), worktree_path: wt.clone(), branch: "feat-commit-me".into() }];
        let m = merge_worktrees_to_main_sync(&repo, &targets, &tmp_dir);
        assert_eq!(m.applied, vec!["t1".to_string()]);
        // 在 commit 之前清理 → 主 HEAD 未含此文件，绝不能删 worktree
        let before_commit_clean = cleanup_identical_worktrees_sync(&repo, &targets, &git_str(&repo, &["rev-parse", "HEAD"]).unwrap());
        assert!(before_commit_clean.is_empty() && wt.exists(), "never clean worktree before its content is committed");

        ok_git(&repo, &["add", "-A"]);
        ok_git(&repo, &["commit", "-m", "user asked commit"]);
        let new_head = git_str(&repo, &["rev-parse", "HEAD"]).unwrap();
        let removed = cleanup_identical_worktrees_sync(&repo, &targets, &new_head);
        assert_eq!(removed, vec!["t1".to_string()], "identical worktree cleaned after commit");
        assert!(!wt.exists(), "worktree dir removed");
        assert!(!branch_still_exists(&repo, "feat-commit-me"), "worktree branch deleted");
        assert_eq!(fs::read_to_string(repo.join("feature.txt")).unwrap(), "complete feature\n");
    }

    #[test]
    fn commit_message_sanitizer_rejects_multiline_and_danger() {
        assert_eq!(sanitize_commit_message("feat: 支持自动合并\n第二行解释").as_deref(), Some("feat: 支持自动合并"));
        assert_eq!(sanitize_commit_message("\"fix: 修复登录\"").as_deref(), Some("fix: 修复登录"));
        assert!(sanitize_commit_message("--amend").is_none());
        assert!(sanitize_commit_message("   ").is_none());
    }

    #[test]
    fn three_way_merge_lands_separable_overlapping_file_edits_that_plain_apply_fails_on() {
        let tmp = temp_dir("wt-3way-automerge");
        let repo = tmp.path.join("repo");
        init_repo(&repo);
        fs::write(repo.join("shared.txt"), "L1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10\n").unwrap();
        ok_git(&repo, &["add", "shared.txt"]);
        ok_git(&repo, &["commit", "-m", "add shared"]);
        let wt = make_worktree(&repo, "feat-3way");
        let tmp_dir = tmp.path.join("priv-tmp");

        // Worker 改 L2，主工作区（不 commit）改 L9：同文件上下文 diff 相距 7 行默认 context=3 不重叠时也能套，改成紧邻区域验证三方合并优势
        fs::write(wt.join("shared.txt"), "L1\nWORKER-L2\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10\n").unwrap();
        fs::write(repo.join("shared.txt"), "L1\nL2\nL3\nL4\nMAIN-L5\nL6\nL7\nL8\nL9\nL10\n").unwrap();

        let targets = vec![WorktreeTarget { task_id: "t-3way".into(), worktree_path: wt, branch: "feat-3way".into() }];
        let r = merge_worktrees_to_main_sync(&repo, &targets, &tmp_dir);
        assert_eq!(r.conflicted.len(), 0, "可三方合并的同文件改动不应再误报冲突：{}", r.summary);
        assert_eq!(r.three_way_merged, vec!["t-3way".to_string()]);
        let text = fs::read_to_string(repo.join("shared.txt")).unwrap();
        assert!(text.contains("WORKER-L2") && text.contains("MAIN-L5"), "双方改动都必须保留在主工作区：{text}");
    }

    #[test]
    fn conflict_resolve_prepare_backup_finalize_never_writes_dirty_to_main_and_cleans_temp() {
        let tmp = temp_dir("wt-conflict-resolve-e2e");
        let repo = tmp.path.join("repo");
        init_repo(&repo);
        fs::write(repo.join("code.py"), "def f():\n    return 'base'\n").unwrap();
        ok_git(&repo, &["add", "code.py"]);
        ok_git(&repo, &["commit", "-m", "add code.py"]);
        let wt = make_worktree(&repo, "feat-conflict");

        // 真冲突：worker 改同一行，主工作区不 commit 改同一行
        fs::write(wt.join("code.py"), "def f():\n    return 'USEFUL_WORKER_FEATURE'\n").unwrap();
        fs::write(repo.join("code.py"), "def f():\n    return 'MAIN_CURRENT_VALUE'\n").unwrap();
        let head_before = git_str(&repo, &["rev-parse", "HEAD"]).unwrap();

        let targets = vec![WorktreeTarget { task_id: "w-conflict".into(), worktree_path: wt.clone(), branch: "feat-conflict".into() }];
        let prep = prepare_conflict_resolve_sync(&repo, "run_conflict_e2e_1", &targets, &targets).unwrap();
        let resolve_dir = PathBuf::from(&prep.resolve_path);
        assert!(resolve_dir.starts_with(repo.canonicalize().unwrap().join(".nezha").join("worktrees")));
        assert!(!prep.conflict_files.is_empty() || fs::read_to_string(resolve_dir.join("code.py")).unwrap().contains("<<<<<<<"), "隔离目录应有冲突现场：{:?}", prep);

        // 备份文件真实存在且非空，原始 worker 改动可恢复
        let backup_dir = PathBuf::from(&prep.backup_dir);
        let bp = backup_dir.join("w-conflict.patch");
        assert!(bp.is_file(), "worker 补丁备份必须存在：{}", bp.display());
        let bp_content = fs::read_to_string(&bp).unwrap();
        assert!(bp_content.contains("USEFUL_WORKER_FEATURE"), "备份补丁必须包含 worker 原始改动内容");

        // 未解冲突（仍有标记）直接 finalize → 拒绝落地，主工作区原样未动、HEAD 不变
        let early = finalize_conflict_resolve_sync(&repo, &resolve_dir, &prep.base_commit, None, false).unwrap();
        assert!(!early.ok, "带冲突标记绝不能写主工作区");
        assert_eq!(fs::read_to_string(repo.join("code.py")).unwrap(), "def f():\n    return 'MAIN_CURRENT_VALUE'\n");
        assert_eq!(git_str(&repo, &["rev-parse", "HEAD"]).unwrap(), head_before);

        // 模拟价值筛查：保留有用的 WORKER_FEATURE、舍弃没用的旧值，写出干净代码
        fs::write(resolve_dir.join("code.py"), "def f():\n    return 'USEFUL_WORKER_FEATURE'\n").unwrap();
        let fin = finalize_conflict_resolve_sync(&repo, &resolve_dir, &prep.base_commit, None, false).unwrap();
        assert!(fin.ok, "干净解算结果应成功落地：{:?}", fin);
        assert!(fin.landed_files.iter().any(|f| f == "code.py"));
        assert_eq!(fs::read_to_string(repo.join("code.py")).unwrap(), "def f():\n    return 'USEFUL_WORKER_FEATURE'\n");
        assert_eq!(git_str(&repo, &["rev-parse", "HEAD"]).unwrap(), head_before, "落地只改工作区不 commit，主 HEAD 必须不变");
        assert!(!resolve_dir.exists(), "成功落地后临时冲突处理目录必须已自动清理");
    }

    #[test]
    fn verify_command_failure_blocks_landing_to_main_worktree() {
        let tmp = temp_dir("wt-conflict-verify-gate");
        let repo = tmp.path.join("repo");
        init_repo(&repo);
        let wt = make_worktree(&repo, "feat-verify");
        let targets = vec![WorktreeTarget { task_id: "w-v".into(), worktree_path: wt.clone(), branch: "feat-verify".into() }];
        let prep = prepare_conflict_resolve_sync(&repo, "run_verify_gate_1", &targets, &targets).unwrap();
        let resolve_dir = PathBuf::from(&prep.resolve_path);
        fs::write(resolve_dir.join("extra.txt"), "new\n").unwrap();
        let r = finalize_conflict_resolve_sync(&repo, &resolve_dir, &prep.base_commit, Some("exit 3"), true).unwrap();
        assert!(!r.ok && r.reason.as_deref().unwrap().contains("验证未通过"));
        assert!(!repo.join("extra.txt").exists(), "验证命令未通过时绝不在主工作区产生文件");
        cleanup_resolve_worktree_sync(&repo, &resolve_dir, &prep.branch);
    }

    #[test]
    fn merge_summary_distinguishes_branch_committed_vs_uncommitted_and_commit_prompt() {
        let tmp = temp_dir("wt-merge-summary-ancestor");
        let repo = tmp.path.join("repo");
        init_repo(&repo);
        let tmp_dir = tmp.path.join("priv-tmp");
        let wt_a = make_worktree(&repo, "worker-direct-commit");
        let wt_b = make_worktree(&repo, "worker-uncommitted");

        // 场景 A：子会话在自己的分支上 commit，并已合入/推送到主分支 HEAD（main HEAD 包含 worker HEAD）
        fs::write(wt_a.join("from_worker_a.txt"), "done by worker A\n").unwrap();
        ok_git(&wt_a, &["add", "."]);
        ok_git(&wt_a, &["commit", "-m", "worker A direct commit"]);
        ok_git(&repo, &["merge", "--no-ff", "worker-direct-commit", "-m", "merge worker A"]);
        assert!(wt_head_is_ancestor(&repo, &wt_a, &git_str(&repo, &["rev-parse", "HEAD"]).unwrap()), "--is-ancestor 必须命中");

        // 场景 B：另一个 worker 只改了文件未 commit
        fs::write(wt_b.join("from_worker_b.txt"), "uncommitted change from worker B\n").unwrap();

        let targets = vec![
            WorktreeTarget { task_id: "wA".into(), worktree_path: wt_a.clone(), branch: "worker-direct-commit".into() },
            WorktreeTarget { task_id: "wB".into(), worktree_path: wt_b.clone(), branch: "worker-uncommitted".into() },
        ];
        let r = merge_worktrees_to_main_sync(&repo, &targets, &tmp_dir);
        assert_eq!(r.in_current_branch, vec!["wA".to_string()], "已在主分支 HEAD 的 worker 归入已在分支：{}", r.summary);
        assert_eq!(r.applied, vec!["wB".to_string()], "未提交的 worker B 本次合入工作区：{}", r.summary);
        assert_eq!(r.skipped_empty.len(), 0);
        assert!(r.summary.contains("已由子会话直接提交进当前分支或内容已在 HEAD 中 1 项"), "{}", r.summary);
        assert!(r.summary.contains("本次新合入 1 项"), "{}", r.summary);
        assert!(r.summary.contains("主工作区有未提交改动，说「提交」我再自动提交"), "确有未提交改动才提示提交：{}", r.summary);

        // 场景 C：主工作区把未提交改动也提交后，再核对一次 → 全部已在分支且无未提交改动，绝不再提示去「提交」
        ok_git(&repo, &["add", "."]);
        ok_git(&repo, &["commit", "-m", "commit merged worker B"]);
        let r2 = merge_worktrees_to_main_sync(&repo, &targets, &tmp_dir);
        assert_eq!(r2.applied.len(), 0);
        assert_eq!(
            r2.in_current_branch.len() + r2.skipped_already.len(),
            2,
            "两个 worker 改动都已在分支/工作区中（0 待合入）：{}",
            r2.summary
        );
        assert!(!r2.summary.contains("说「提交」"), "无未提交改动绝不提示去提交：{}", r2.summary);
        assert!(r2.summary.contains("无需再提交"), "{}", r2.summary);

        // 纯函数边界：真正无差异但未进分支（skipped_empty）且无未提交改动时也不提示提交
        let empty_report = WorkspaceMergeReport {
            skipped_empty: vec!["x".into()],
            summary: String::new(),
            ..Default::default()
        };
        let s = format_workspace_merge_summary(&empty_report, false, "abc1234");
        assert!(s.contains("无文件改动 1 项") && !s.contains("说「提交」") && s.contains("无未提交改动"));
    }

}
