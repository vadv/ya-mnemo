//! Установка pi-расширения в репозиторий: файлы зашиты в бинарник, ключ и
//! секрет `.pi/mnemo.json` (600) готовятся через API.
//!
//! Если `.pi/mnemo.json` уже есть, обновляются только файлы: банк и ключ
//! берутся из него, конфиг CLI не участвует. Перевыпуск ключа и смена банка —
//! только с явным `--bank`; тогда хватает ключа банка, а админ-ключ ещё и создаёт
//! банк, если его нет, и выдаёт банковский ключ, сам в репозиторий не попадая.

use crate::{cli, render, Opts};
use std::path::{Path, PathBuf};

/// Содержимое расширения компилируется в бинарник: репозиторий ya-mnemo
/// рядом не нужен, релизный архив самодостаточен.
const EXT_TS: &str = include_str!("../../pi-extension/index.ts");
const SEARCH_TS: &str = include_str!("../../pi-extension/search.ts");
const SKILL_MD: &str = include_str!("../../pi-extension/SKILL.md");

/// Что делает запуск: обновить файлы или подключить заново.
#[derive(Debug, PartialEq)]
enum Mode {
    /// Конфиг уже есть, банк не назван явно: трогаем только файлы.
    Refresh,
    /// Ключ и конфиг пишутся заново.
    Provision,
}

/// Существующий конфиг — источник банка: обновление файлов не меняет банк и не
/// выпускает ключ, даже если в конфиге CLI записан другой банк.
fn mode(existing: bool, explicit_bank: bool) -> Mode {
    if existing && !explicit_bank {
        Mode::Refresh
    } else {
        Mode::Provision
    }
}

pub async fn cmd(o: &Opts) -> anyhow::Result<()> {
    let root = resolve_root(o.positional.first().map(String::as_str).unwrap_or(""))?;
    let color = render::decide(o.color);
    let cfg_path = root.join(".pi/mnemo.json");
    let existing = std::fs::read_to_string(&cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<ProjectConfig>(&s).ok());

    if mode(existing.is_some(), o.bank.is_some()) == Mode::Refresh {
        let bank = existing
            .as_ref()
            .map(|c| c.bank.as_str())
            .unwrap_or_default();
        layout(&root)?;
        ignore_secret(&root)?;
        report(
            &root,
            &cfg_path,
            bank,
            "конфиг не тронут",
            "сохранён",
            color,
        );
        return Ok(());
    }

    let cred = cli::resolve(o.url.clone(), o.key.clone(), o.bank.clone());
    let bank = cred
        .bank
        .clone()
        .ok_or_else(|| anyhow::anyhow!("нужен банк: --bank B"))?;
    let (base, key) = cred.service()?;
    let base = base.trim_end_matches('/');
    // /v1/status отдают только админу: 200 — админ-ключ, 403 — ключ банка.
    let admin = cli::probe(&format!("{base}/v1/status"), key)? == 200;
    let mut bank_status = "уже существует";
    match stats(base, &bank, key)? {
        200 => {}
        404 if admin => {
            let (status, _) = cli::call_status(
                "POST",
                &format!("{base}/v1/banks"),
                key,
                Some((
                    "application/json",
                    serde_json::json!({ "key": bank }).to_string(),
                )),
            )?;
            bank_status = if status == 201 {
                "создан"
            } else {
                "уже существует"
            };
        }
        // Сервер не раскрывает, что именно: чужой банк тоже отдаёт 404.
        404 => anyhow::bail!(
            "ключ не подходит к банку {bank} или банка нет; создать банк может админ: mnemo bank create {bank}"
        ),
        s => anyhow::bail!("сервис не принял ключ: HTTP {s}"),
    }
    let key_status;
    let api_key = if admin {
        let res = cli::call(
            "POST",
            &format!("{base}/v1/admin/keys"),
            key,
            Some((
                "application/json",
                serde_json::json!({ "scope": "bank", "bank": bank, "label": "pi-extension" })
                    .to_string(),
            )),
        )?;
        key_status = "выдан";
        if existing.is_some() {
            eprintln!(
                "{}",
                render::meta(
                    "прежний ключ банка действует до отзыва: mnemo key list, mnemo key revoke",
                    color,
                )
            );
        }
        res["key"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("сервис не вернул полный ключ"))?
            .to_string()
    } else {
        key_status = "использован";
        key.to_string()
    };
    write_config(&root, base, &api_key, &bank)?;
    layout(&root)?;
    ignore_secret(&root)?;
    report(&root, &cfg_path, &bank, bank_status, key_status, color);
    Ok(())
}

/// Итог: что где лежит. Подсказка — в stderr, stdout остаётся под grep.
fn report(
    root: &Path,
    cfg_path: &Path,
    bank: &str,
    bank_status: &str,
    key_status: &str,
    color: bool,
) {
    println!(
        "{}",
        render::ok(&format!("банк {bank}: {bank_status}"), color)
    );
    println!(
        "расширение: {}",
        root.join(".pi/extensions/mnemo/index.ts").display()
    );
    println!(
        "навык:      {}",
        root.join(".agents/skills/mnemo/SKILL.md").display()
    );
    println!(
        "конфиг:     {} (600, ключ {key_status})",
        cfg_path.display()
    );
    eprintln!(
        "{}",
        render::meta("перезапустите pi в этом репозитории", color)
    );
}

/// Статус банка по ключу: 200 — ключ подходит; 404 — банка нет или ключ от другого банка.
fn stats(base: &str, bank: &str, key: &str) -> anyhow::Result<u16> {
    cli::probe(
        &format!("{base}/v1/banks/{}/stats", cli::esc_path(bank)),
        key,
    )
}

/// Из `.pi/mnemo.json` нужен только банк: при обновлении файлов конфиг не трогаем.
#[derive(serde::Deserialize)]
struct ProjectConfig {
    bank: String,
}

/// Каталог проекта: позиционный аргумент, иначе вверх от cwd.
fn resolve_root(positional_dir: &str) -> anyhow::Result<PathBuf> {
    let start = if positional_dir.is_empty() {
        std::env::current_dir()?
    } else {
        PathBuf::from(positional_dir)
    };
    find_root(&start).ok_or_else(|| {
        anyhow::anyhow!(
            "не найден корень репозитория (.git/.pi) у {}; укажите каталог: mnemo install-ext DIR",
            start.display()
        )
    })
}

/// Корень репозитория: ближайший предок с `.git` или `.pi`.
pub(super) fn find_root(from: &Path) -> Option<PathBuf> {
    from.ancestors()
        .find(|d| d.join(".git").exists() || d.join(".pi").exists())
        .map(Path::to_path_buf)
}

/// Раскладка файлов расширения: только внутрь репозитория, ничего в ~/.pi.
fn layout(root: &Path) -> anyhow::Result<()> {
    let ext = root.join(".pi/extensions/mnemo");
    let skill = root.join(".agents/skills/mnemo");
    std::fs::create_dir_all(&ext)?;
    std::fs::create_dir_all(&skill)?;
    std::fs::write(ext.join("search.ts"), SEARCH_TS)?;
    std::fs::write(ext.join("index.ts"), EXT_TS)?;
    std::fs::write(skill.join("SKILL.md"), SKILL_MD)?;
    Ok(())
}

/// Секрет проекта: 600, чтобы ключ не читали соседние процессы пользователя.
fn write_config(root: &Path, base_url: &str, api_key: &str, bank: &str) -> anyhow::Result<()> {
    let path = root.join(".pi/mnemo.json");
    // .pi может ещё не существовать: конфиг пишется до раскладки файлов.
    std::fs::create_dir_all(root.join(".pi"))?;
    let body = serde_json::json!({ "baseUrl": base_url, "apiKey": api_key, "bank": bank });
    std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&body)?))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Ключ не должен уехать в коммит: `.pi/mnemo.json` в `.gitignore` репозитория.
fn ignore_secret(root: &Path) -> anyhow::Result<()> {
    if !root.join(".git").exists() {
        return Ok(());
    }
    let path = root.join(".gitignore");
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    if current.lines().any(|l| l.trim() == ".pi/mnemo.json") {
        return Ok(());
    }
    let mut next = current;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(".pi/mnemo.json\n");
    std::fs::write(&path, next)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mnemo-install-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn bank_is_a_flag_and_dir_is_positional() {
        // Пустой позиционный — ошибка использования, а не пустой каталог.
        assert!(
            Opts::parse("install-ext", &args(&[""])).is_err(),
            "пустой аргумент — ошибка использования"
        );
        let o = Opts::parse("install-ext", &args(&["/tmp/x", "--bank", "demo"])).unwrap();
        assert_eq!(o.positional, vec!["/tmp/x".to_string()]);
        assert_eq!(o.bank.as_deref(), Some("demo"));
    }

    #[test]
    fn existing_config_is_refreshed_unless_bank_is_explicit() {
        // Обновление файлов не должно зависеть от банка в конфиге CLI.
        assert_eq!(mode(true, false), Mode::Refresh);
        // Явный --bank — перевыпуск ключа или смена банка.
        assert_eq!(mode(true, true), Mode::Provision);
        assert_eq!(mode(false, false), Mode::Provision);
    }

    #[test]
    fn layout_writes_embedded_files() {
        let root = tmp("layout");
        layout(&root).unwrap();
        let ext = std::fs::read_to_string(root.join(".pi/extensions/mnemo/index.ts")).unwrap();
        let search = std::fs::read_to_string(root.join(".pi/extensions/mnemo/search.ts")).unwrap();
        let skill = std::fs::read_to_string(root.join(".agents/skills/mnemo/SKILL.md")).unwrap();
        assert!(ext.contains("mnemo_search"), "расширение зашито в бинарник");
        assert_eq!(search, SEARCH_TS);
        assert!(skill.contains("name: mnemo"), "навык зашит в бинарник");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn config_is_camel_case_and_private() {
        let root = tmp("config");
        write_config(&root, "http://x:8090", "mnemo_secret", "demo").unwrap();
        let path = root.join(".pi/mnemo.json");
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["baseUrl"], "http://x:8090");
        assert_eq!(v["apiKey"], "mnemo_secret");
        assert_eq!(v["bank"], "demo");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "ключ не должен читаться группой/остальными"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gitignore_appends_once_and_only_in_git_repo() {
        let root = tmp("ignore");
        // без .git ничего не создаём
        ignore_secret(&root).unwrap();
        assert!(!root.join(".gitignore").exists());
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "target\n").unwrap();
        ignore_secret(&root).unwrap();
        ignore_secret(&root).unwrap();
        let s = std::fs::read_to_string(root.join(".gitignore")).unwrap();
        assert_eq!(s, "target\n.pi/mnemo.json\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_root_walks_up() {
        let root = tmp("root");
        std::fs::create_dir(root.join(".git")).unwrap();
        let nested = root.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(find_root(&nested).unwrap(), root);
        let _ = std::fs::remove_dir_all(&root);
    }
}
