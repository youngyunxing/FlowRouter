//! 并行协同「先合到独立集成工作区、再审唯一合并版」后端（2026-12-27 用户拍板 A 方案）：
//! - 不动主工作目录、不 commit 主分支、不碰 worker 真实 git index（用 `GIT_INDEX_FILE` 临时 index + `commit-tree` 生成各 worker 快照提交）；
//! - 在专属 `.nezha/worktrees/integ-<suffix>`（分支 `nezha/collab-integ-<suffix>`）里用原生 `git merge`（ort 三方合并）依次合并各 worker 快照：
//!   同文件不同行改动自动合并成功，只有真冲突才留下冲突文件，交给负责人解冲突后在集成目录 `finalize` 提交完成 merge；
//! - 下一个周期 `git merge` 只合并上一快照之后的新增量（按 ancestry merge-base），已解决的冲突不会反复重冲突。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::{Deserialize, Serialize};

use crate::autonomy::store::{ensure_private_dir, ensure_private_file, truncate_chars, validate_id_component};
use crate::worktree_sync::{merge_worktrees_to_main_sync, WorktreeTarget, WorkspaceMergeReport};

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationSyncReport {
    pub integration_path: String,
    pub branch: String,
    pub base_ref: String,
    pub merged_count: usize,
    pub has_conflicts: bool,
    pub conflict_files: Vec<String>,
    pub summary: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct IntegrationState {
    branch: String,
    #[serde(default)]
    base_commit: String,
    snapshots: BTreeMap<String, String>,
    pending_merge_task_id: Option<String>,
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

fn git_output(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    git_output_env(cwd, args, &[])
}

fn git_str(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = git_output(cwd, args)?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(truncate_chars(&err, 240).0);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_str_env(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String, String> {
    let out = git_output_env(cwd, args, envs)?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(truncate_chars(&err, 240).0);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn commit_all_in_integration(wt: &Path, msg: &str) -> Result<(), String> {
    let add = git_output(wt, &["add", "-A"])?;
    if !add.status.success() {
        return Err(format!("集成工作区 git add 失败：{}", String::from_utf8_lossy(&add.stderr)));
    }
    let clean = git_output(wt, &["diff", "--cached", "--quiet"])?.status.success();
    // 若存在 MERGE_HEAD（冲突解决收尾），即使没有新 diff 也要允许 commit 完成 merge
    let has_merge_head = git_output(wt, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).map(|o| o.status.success()).unwrap_or(false);
    if clean && !has_merge_head {
        return Ok(());
    }
    let commit = git_output(
        wt,
        &[
            "-c",
            "user.name=FlowRouter Collab",
            "-c",
            "user.email=collab-integration@local",
            "commit",
            "--no-verify",
            "--no-gpg-sign",
            "-m",
            msg,
        ],
    )?;
    if !commit.status.success() {
        return Err(format!("集成快照提交失败：{}", truncate_chars(&String::from_utf8_lossy(&commit.stderr), 200).0));
    }
    Ok(())
}

fn unmerged_files(wt: &Path) -> Vec<String> {
    git_output(wt, &["ls-files", "-u"])
        .ok()
        .map(|o| {
            let txt = String::from_utf8_lossy(&o.stdout);
            let set: BTreeSet<String> = txt
                .lines()
                .filter_map(|l| l.split_whitespace().nth(3).map(str::to_string))
                .collect();
            set.into_iter().collect()
        })
        .unwrap_or_default()
}

fn marker_conflict_files(wt: &Path, extra_candidates: &[String]) -> Vec<String> {
    let mut all: BTreeSet<String> = unmerged_files(wt).into_iter().collect();
    for p in extra_candidates {
        all.insert(p.clone());
    }
    all.into_iter()
        .filter(|rel| {
            let full = wt.join(rel);
            let Ok(meta) = fs::metadata(&full) else { return false };
            if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
                return false;
            }
            fs::read_to_string(&full)
                .map(|txt| txt.lines().any(|l| l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> ") || l == "======="))
                .unwrap_or(false)
        })
        .collect()
}


fn make_integration_report(
    integ_dir: &Path,
    branch: &str,
    main_head_now: &str,
    base_commit: &str,
    merged_count: usize,
    has_conflicts: bool,
    conflict_files: Vec<String>,
    summary: String,
) -> IntegrationSyncReport {
    IntegrationSyncReport {
        integration_path: integ_dir.to_string_lossy().to_string(),
        branch: branch.to_string(),
        base_ref: if base_commit.is_empty() { main_head_now.to_string() } else { base_commit.to_string() },
        merged_count,
        has_conflicts,
        conflict_files,
        summary,
    }
}

fn state_path(state_dir: &Path, suffix: &str) -> PathBuf {
    state_dir.join(format!("integration-{suffix}.json"))
}

fn load_state(state_dir: &Path, suffix: &str, default_branch: &str, default_base: &str) -> IntegrationState {
    fs::read_to_string(state_path(state_dir, suffix))
        .ok()
        .and_then(|s| serde_json::from_str::<IntegrationState>(&s).ok())
        .filter(|s| s.branch == default_branch)
        .map(|mut st| {
            if st.base_commit.is_empty() {
                st.base_commit = default_base.to_string();
            }
            st
        })
        .unwrap_or_else(|| IntegrationState {
            branch: default_branch.to_string(),
            base_commit: default_base.to_string(),
            snapshots: BTreeMap::new(),
            pending_merge_task_id: None,
        })
}

fn save_state(state_dir: &Path, suffix: &str, st: &IntegrationState) -> Result<(), String> {
    ensure_private_dir(state_dir)?;
    let p = state_path(state_dir, suffix);
    let bytes = serde_json::to_vec_pretty(st).map_err(|e| format!("序列化集成状态失败：{e}"))?;
    fs::write(&p, bytes).map_err(|e| format!("写入集成状态失败：{e}"))?;
    ensure_private_file(&p)?;
    Ok(())
}

fn build_worker_snapshot_commit(wt: &Path, parent: &str, label: &str, state_dir: &Path, idx_name: &str) -> Result<String, String> {
    ensure_private_dir(state_dir)?;
    let idx = state_dir.join(format!(".idx-{idx_name}"));
    let idx_str = idx.to_string_lossy().to_string();
    let _ = fs::remove_file(&idx);
    let env = [("GIT_INDEX_FILE", idx_str.as_str())];
    let r1 = git_str_env(wt, &["read-tree", "HEAD"], &env);
    if let Err(e) = r1 {
        let _ = fs::remove_file(&idx);
        return Err(format!("{label} 读取基线 index 失败：{e}"));
    }
    let add = git_output_env(wt, &["add", "-A"], &env)?;
    if !add.status.success() {
        let _ = fs::remove_file(&idx);
        return Err(format!("{label} 暂存快照失败：{}", truncate_chars(&String::from_utf8_lossy(&add.stderr), 200).0));
    }
    let tree = git_str_env(wt, &["write-tree"], &env);
    let _ = fs::remove_file(&idx);
    let tree = tree?;
    let msg = format!("chore(collab): worker snapshot {label}");
    let commit = git_str(wt, &["commit-tree", &tree, "-p", parent, "-m", &msg])?;
    if commit.is_empty() {
        return Err(format!("{label} 生成快照提交失败"));
    }
    Ok(commit)
}

fn same_git_common_dir(project_root: &Path, wt: &Path) -> bool {
    let Ok(a) = git_str(project_root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) else { return false };
    let Ok(b) = git_str(wt, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) else { return false };
    let ca = PathBuf::from(&a).canonicalize().unwrap_or_else(|_| PathBuf::from(a));
    let cb = PathBuf::from(&b).canonicalize().unwrap_or_else(|_| PathBuf::from(b));
    ca == cb
}

fn ensure_integration_worktree(root: &Path, branch: &str, integ_dir: &Path) -> Result<(), String> {
    if integ_dir.join(".git").exists() || integ_dir.exists() {
        if git_output(integ_dir, &["rev-parse", "--git-dir"]).map(|o| o.status.success()).unwrap_or(false) {
            return Ok(());
        }
        return Err(format!("集成目录已存在但不是 git worktree：{}", integ_dir.display()));
    }
    if let Some(parent) = integ_dir.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建 worktrees 父目录失败：{e}"))?;
    }
    let branch_exists = git_output(root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")]).map(|o| o.status.success()).unwrap_or(false);
    let integ_str = integ_dir.to_string_lossy().to_string();
    let out = if branch_exists {
        git_output(root, &["worktree", "add", &integ_str, branch])?
    } else {
        git_output(root, &["worktree", "add", "-b", branch, &integ_str, "HEAD"])?
    };
    if !out.status.success() {
        return Err(format!("创建集成 worktree 失败：{}", truncate_chars(&String::from_utf8_lossy(&out.stderr), 200).0));
    }
    Ok(())
}

/// 同步并行 worker 快照到独立集成工作区（`finalize_only=true` 时只把已在集成目录解决完冲突的结果提交收尾）。
pub(crate) fn sync_integration_worktree_sync(
    project_root: &Path,
    run_id: &str,
    targets: &[WorktreeTarget],
    state_dir: &Path,
    finalize_only: bool,
) -> Result<IntegrationSyncReport, String> {
    validate_id_component(run_id)?;
    let root = project_root.canonicalize().map_err(|e| format!("项目目录无效：{e}"))?;
    let suffix: String = run_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(16).collect();
    let suffix = if suffix.is_empty() { "run".to_string() } else { suffix };
    let branch = format!("nezha/collab-integ-{suffix}");
    let integ_dir = root.join(".nezha").join("worktrees").join(format!("integ-{suffix}"));
    ensure_integration_worktree(&root, &branch, &integ_dir)?;
    let main_head_now = git_str(&root, &["rev-parse", "HEAD"])?;
    let mut state = load_state(state_dir, &suffix, &branch, &main_head_now);


    if finalize_only {
        // 先把负责人改好的文件 git add 进 index（清除 git 的未合并 stage 1/2/3 标记），再扫描是否仍残留冲突标记文本
        let _ = git_output(&integ_dir, &["add", "-A"]);
        let changed: Vec<String> = git_output(&integ_dir, &["diff", "--name-only", "HEAD"])
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect())
            .unwrap_or_default();
        let markers = marker_conflict_files(&integ_dir, &changed);
        if !markers.is_empty() {
            return Ok(make_integration_report(&integ_dir, &branch, &main_head_now, &state.base_commit, 
                0,
                true,
                markers,
                "集成工作区仍有残留冲突标记（<<<<<<< 等），继续请负责人处理".to_string(),
            ));
        }
        // 先取 MERGE_HEAD（即刚冲突的 worker 快照 commit sha），commit 后 MERGE_HEAD 文件会被 git 清除
        let merge_head_before = git_str(&integ_dir, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).ok().filter(|s| !s.is_empty());
        commit_all_in_integration(&integ_dir, "chore(collab): resolve integration merge conflicts")?;
        if let Some(pending_id) = state.pending_merge_task_id.take() {
            if let Some(mh) = merge_head_before {
                state.snapshots.insert(pending_id, mh);
            }
        }
        save_state(state_dir, &suffix, &state)?;
        return Ok(make_integration_report(&integ_dir, &branch, &main_head_now, &state.base_commit, 1, false, Vec::new(), format!("冲突解决结果已提交到集成分支 {branch}，集成版本已就绪可审查")));
    }

    // 正常合并周期：若上轮留下未完成的 merge（未 finalize）直接先报冲突，不在未合并索引上叠加 merge
    let pre_unmerged = unmerged_files(&integ_dir);
    if !pre_unmerged.is_empty() {
        let markers = marker_conflict_files(&integ_dir, &pre_unmerged);
        return Ok(make_integration_report(&integ_dir, &branch, &main_head_now, &state.base_commit, 0, true, if markers.is_empty() { pre_unmerged } else { markers }, "集成工作区存在待处理的合并冲突文件，需先解冲突".to_string()));
    }

    // 先把集成工作区里可能有的未提交改动收成一个本地集成快照，保证后续 git merge 干净执行（不动主目录/worker）
    commit_all_in_integration(&integ_dir, "chore(collab): integration checkpoint before next sync")?;

    let mut merged_count = 0usize;
    for (idx, t) in targets.iter().enumerate() {
        let Ok(wt) = t.worktree_path.canonicalize() else {
            return Err(format!("子任务 {} 的 worktree 目录不存在", t.task_id));
        };
        if !same_git_common_dir(&root, &wt) {
            return Err(format!("子任务 {} 的 worktree 不属于同一 git 仓库，拒绝合并", t.task_id));
        }
        let wt_head = git_str(&wt, &["rev-parse", "HEAD"])?;
        let parent = state
            .snapshots
            .get(&t.task_id)
            .filter(|sha| !sha.is_empty() && git_output(&wt, &["cat-file", "-e", sha.as_str()]).map(|o| o.status.success()).unwrap_or(false))
            .cloned()
            .unwrap_or(wt_head);
        let snap = build_worker_snapshot_commit(&wt, &parent, &t.task_id, state_dir, &format!("{}-{idx}", run_id))?;

        // 快照树与集成工作区当前 HEAD 完全一致（该 worker 自上次合并后无新改动）→ 跳过无需 merge
        let integ_head_tree = git_str(&integ_dir, &["rev-parse", "HEAD^{tree}"])?;
        let snap_tree = git_str(&integ_dir, &["rev-parse", &format!("{snap}^{{tree}}")])?;
        if integ_head_tree == snap_tree {
            state.snapshots.insert(t.task_id.clone(), snap);
            continue;
        }

        let out = git_output(&integ_dir, &["merge", "--no-ff", "--no-verify", "-m", &format!("chore(collab): merge worker {} snapshot", t.task_id), &snap])?;
        if out.status.success() {
            state.snapshots.insert(t.task_id.clone(), snap);
            merged_count += 1;
            save_state(state_dir, &suffix, &state)?;
            continue;
        }
        let unmerged = unmerged_files(&integ_dir);
        if unmerged.is_empty() {
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            let _ = git_output(&integ_dir, &["merge", "--abort"]);
            return Err(format!("合并子任务 {} 快照失败：{}", t.task_id, truncate_chars(&stderr, 200).0));
        }
        state.pending_merge_task_id = Some(t.task_id.clone());
        // 注意：merge 冲突时 MERGE_HEAD 指向未完成的 snap，commit finalize 后第二父就是它；先把 snap 记在 pending
        let _ = save_state(state_dir, &suffix, &state);
        let markers = marker_conflict_files(&integ_dir, &unmerged);
        let files = if markers.is_empty() { unmerged } else { markers };
        let summary = format!(
            "已合入 {} 个子任务的最新改动到独立集成工作区；在文件 {} 等 {} 处存在冲突，需先解冲突再审",
            merged_count,
            files.first().cloned().unwrap_or_default(),
            files.len()
        );
        return Ok(make_integration_report(&integ_dir, &branch, &main_head_now, &state.base_commit, merged_count, true, files, summary));
    }

    save_state(state_dir, &suffix, &state)?;
    let summary = format!("{} 个子任务代码已在独立集成工作区 {} 自动三方合并完成（无冲突），直接审查合并后的唯一版本", targets.len(), integ_dir.to_string_lossy());
    Ok(make_integration_report(&integ_dir, &branch, &main_head_now, &state.base_commit, merged_count, false, Vec::new(), summary))
}

/// 审查通过后把已通过审查的集成工作区结果一次性落到主工作区（复用原子 git apply 幂等落地逻辑，不动 HEAD/不 commit 主分支）。
pub(crate) fn merge_integration_to_main_sync(project_root: &Path, integration_path: &Path, run_id: &str) -> Result<WorkspaceMergeReport, String> {
    let root = project_root.canonicalize().map_err(|e| format!("项目目录无效：{e}"))?;
    let wt = integration_path.canonicalize().map_err(|e| format!("集成工作区目录无效：{e}"))?;
    if !same_git_common_dir(&root, &wt) {
        return Err("集成工作区与主项目不是同一 git 仓库，拒绝落地".to_string());
    }
    let tmp = crate::worktree_sync::prepare_tmp_dir()?;
    let target = WorktreeTarget {
        task_id: format!("integration-{}", run_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(12).collect::<String>()),
        worktree_path: wt,
        branch: git_str(&integration_path, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default(),
    };
    Ok(merge_worktrees_to_main_sync(&root, &[target], &tmp))
}

#[tauri::command]
pub async fn worktree_sync_integration(
    project_id: String,
    run_id: String,
    task_ids: Vec<String>,
    finalize_only: Option<bool>,
) -> Result<IntegrationSyncReport, String> {
    tokio::task::spawn_blocking(move || {
        let proj = crate::storage::load_projects()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|p| p.id == project_id)
            .ok_or_else(|| "找不到目标项目".to_string())?;
        let tasks = crate::storage::load_project_tasks(project_id.clone()).map_err(|e| e.to_string())?;
        let wanted: BTreeSet<&str> = task_ids.iter().map(String::as_str).collect();
        let mut targets: Vec<WorktreeTarget> = Vec::new();
        for t in &tasks {
            if !wanted.contains(t.id.as_str()) {
                continue;
            }
            if t.worktree_discarded == Some(true) {
                continue;
            }
            let Some(wt) = t.worktree_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) else { continue };
            targets.push(WorktreeTarget {
                task_id: t.id.clone(),
                worktree_path: PathBuf::from(wt),
                branch: t.worktree_branch.clone().unwrap_or_default(),
            });
        }
        // 按调用方给的 task_ids 顺序排，保证冲突优先级与汇报稳定
        targets.sort_by_key(|t| task_ids.iter().position(|id| id == &t.task_id).unwrap_or(usize::MAX));
        let state_dir = crate::worktree_sync::prepare_tmp_dir()?;
        sync_integration_worktree_sync(Path::new(&proj.path), &run_id, &targets, &state_dir, finalize_only.unwrap_or(false))
    })
    .await
    .map_err(|e| format!("集成合并任务异常：{e}"))?
}

#[tauri::command]
pub async fn worktree_merge_integration_to_workspace(
    project_id: String,
    run_id: String,
    integration_path: String,
) -> Result<WorkspaceMergeReport, String> {
    tokio::task::spawn_blocking(move || {
        let proj = crate::storage::load_projects()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|p| p.id == project_id)
            .ok_or_else(|| "找不到目标项目".to_string())?;
        let root = PathBuf::from(&proj.path);
        let wt_root = root.join(".nezha").join("worktrees");
        let wt_canon = Path::new(&integration_path).canonicalize().map_err(|e| format!("集成目录无效：{e}"))?;
        let wts_canon = wt_root.canonicalize().map_err(|e| format!("worktrees 根无效：{e}"))?;
        if !wt_canon.starts_with(&wts_canon) {
            return Err("只允许落地当前项目 .nezha/worktrees 下的集成工作区".to_string());
        }
        merge_integration_to_main_sync(&root, &wt_canon, &run_id)
    })
    .await
    .map_err(|e| format!("集成落地任务异常：{e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autonomy::store::test_support::{temp_dir, TempDirGuard};

    fn run_git(cwd: &Path, args: &[&str]) {
        let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    }

    fn init_repo_with_wts() -> (TempDirGuard, PathBuf, PathBuf, PathBuf) {
        let tmp = temp_dir("collab-integ-test");
        let repo = tmp.path.join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.email", "t@t"]);
        run_git(&repo, &["config", "user.name", "t"]);
        fs::write(repo.join("base.py"), "a = 1\nb = 2\nc = 3\n").unwrap();
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-m", "base"]);

        let wt1 = tmp.path.join("wt1");
        let wt2 = tmp.path.join("wt2");
        run_git(&repo, &["worktree", "add", "-b", "w1", wt1.to_str().unwrap()]);
        run_git(&repo, &["worktree", "add", "-b", "w2", wt2.to_str().unwrap()]);
        (tmp, repo, wt1, wt2)
    }

    #[test]
    fn integration_three_way_merge_combines_disjoint_lines_and_preserves_worker_index_and_main_dir() {
        let (tmp, repo, wt1, wt2) = init_repo_with_wts();
        // 两个 worker 改同一个文件 base.py 的不同行（旧 git apply 会把后者判冲突，三方 merge 应成功）
        fs::write(&wt1.join("base.py"), "a = 100\nb = 2\nc = 3\n").unwrap();
        fs::write(&wt1.join("only_w1.py"), "print('w1')\n").unwrap();
        fs::write(&wt2.join("base.py"), "a = 1\nb = 2\nc = 200\n").unwrap();
        fs::write(&wt2.join("only_w2.py"), "print('w2')\n").unwrap();

        let state_dir = tmp.path.join("state");
        let targets = vec![
            WorktreeTarget { task_id: "t1".into(), worktree_path: wt1.clone(), branch: "w1".into() },
            WorktreeTarget { task_id: "t2".into(), worktree_path: wt2.clone(), branch: "w2".into() },
        ];
        let r = sync_integration_worktree_sync(&repo, "run_test123456", &targets, &state_dir, false).unwrap();
        assert!(!r.has_conflicts, "不同行改动应自动三方合并成功：{}", r.summary);
        let merged_text = fs::read_to_string(Path::new(&r.integration_path).join("base.py")).unwrap();
        assert_eq!(merged_text, "a = 100\nb = 2\nc = 200\n");
        assert!(Path::new(&r.integration_path).join("only_w1.py").exists());
        assert!(Path::new(&r.integration_path).join("only_w2.py").exists());

        // 主工作目录未被改动、worker 真实 index 未被 add -N 污染（保持干净 index 的未暂存改动状态）
        assert_eq!(fs::read_to_string(repo.join("base.py")).unwrap(), "a = 1\nb = 2\nc = 3\n");
        let wt1_status = String::from_utf8_lossy(&Command::new("git").args(["status", "--short"]).current_dir(&wt1).output().unwrap().stdout).to_string();
        assert!(!wt1_status.contains("A "), "worker index 不能被临时索引流程污染：{wt1_status}");
    }

    #[test]
    fn integration_conflict_reported_and_finalize_completes_merge_then_next_delta_merges_cleanly() {
        let (tmp, repo, wt1, wt2) = init_repo_with_wts();
        fs::write(&wt1.join("base.py"), "a = 111\nb = 2\nc = 3\n").unwrap();
        fs::write(&wt2.join("base.py"), "a = 222\nb = 2\nc = 3\n").unwrap();
        let state_dir = tmp.path.join("state2");
        let targets = vec![
            WorktreeTarget { task_id: "t1".into(), worktree_path: wt1.clone(), branch: "w1".into() },
            WorktreeTarget { task_id: "t2".into(), worktree_path: wt2.clone(), branch: "w2".into() },
        ];
        let r1 = sync_integration_worktree_sync(&repo, "run_conflict99", &targets, &state_dir, false).unwrap();
        assert!(r1.has_conflicts);
        assert!(r1.conflict_files.contains(&"base.py".to_string()));

        // 模拟负责人在集成目录解冲突（选定 a=222 保留双方有效值），不改各 worker 原目录
        fs::write(Path::new(&r1.integration_path).join("base.py"), "a = 222\nb = 2\nc = 3\n").unwrap();
        let f1 = sync_integration_worktree_sync(&repo, "run_conflict99", &targets, &state_dir, true).unwrap();
        assert!(!f1.has_conflicts, "finalize 后应无冲突：{:?}", f1.conflict_files);

        // 下一个周期 worker 2 又改了 c 行：增量 merge 后 a=222（已解决结果）保留、c 更新为 333，不重新冲突
        fs::write(&wt2.join("base.py"), "a = 222\nb = 2\nc = 333\n").unwrap();
        let r2 = sync_integration_worktree_sync(&repo, "run_conflict99", &targets, &state_dir, false).unwrap();
        assert!(!r2.has_conflicts, "下一增量合并应干净完成：{}", r2.summary);
        let merged_text = fs::read_to_string(Path::new(&r2.integration_path).join("base.py")).unwrap();
        assert_eq!(merged_text, "a = 222\nb = 2\nc = 333\n");
    }
}
