//! Установка pi-расширения в репозиторий: файлы зашиты в бинарник, банк и
//! ключ готовятся через API, секрет ложится в `.pi/mnemo.json` (600).
//!
//! Повторный запуск идемпотентен: файлы обновляются, валидный конфиг с тем же
//! банком сохраняется (ключ не плодится), банк создаётся только при отсутствии.

use crate::{cli, render, Opts};
use std::path::{Path, PathBuf};

/// Содержимое расширения компилируется в бинарник: репозиторий ya-mnemo
/// рядом не нужен, релизный архив самодостаточен.
const EXT_TS: &str = include_str!("../../pi-extension/index.ts");
const SKILL_MD: &str = include_str!("../../pi-extension/SKILL.md");

pub async fn cmd(o: &Opts) -> anyhow::Result<()> {
    // Первый позиционный может быть директором проекта, а может банком.
    let first = o.positional.first().map(String::as_str).unwrap_or("");
    let root;
    let bank;
    if let Some(b) = o.bank.as_deref() {
        bank = b.to_string();
        root = resolve_root(first, o)?;
    } else if o.positional.len() >= 2 {
        root = resolve_root(first, o)?;
        bank = o.positional[1].clone();
    } else if looks_like_path(first) {
        root = resolve_root(first, o)?;
        bank = o
            .positional
            .get(1)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("нужно имя банка: mnemo install-ext BANK [DIR]"))?;
    } else {
        root = resolve_root("", o)?;
        bank = first.to_string();
        anyhow::ensure!(
            !first.is_empty(),
            "нужно имя банка: mnemo install-ext BANK [DIR] [--bank B] [--dir REPO]"
        );
    }
    anyhow::ensure!(
        !bank.is_empty(),
        "нужно имя банка: mnemo install-ext BANK [DIR] [--bank B] [--dir REPO]"
    );
    let color = render::decide(o.color);

    // Валидный конфиг с тем же банком — ключ не выдаём заново и админ не нужен.
    let cfg_path = root.join(".pi/mnemo.json");
    let existing = std::fs::read_to_string(&cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<ProjectConfig>(&s).ok());
    let keep = match &existing {
        Some(c) if c.bank == *bank => {
            let base = c.base_url.trim_end_matches('/');
            cli::call(
                "GET",
                &format!("{base}/v1/banks/{}/stats", cli::esc_path(&bank)),
                &c.api_key,
                None,
            )
            .is_ok()
        }
        _ => false,
    };

    let mut bank_status = "уже существует";
    let mut key_status = "сохранён";
    if !keep {
        let cred = cli::resolve(o.url.clone(), o.key.clone(), None);
        let (base, admin_key) = cred.service()?;
        let base = base.trim_end_matches('/');
        let (status, _) = cli::call_status(
            "POST",
            &format!("{base}/v1/banks"),
            admin_key,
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
        let res = cli::call(
            "POST",
            &format!("{base}/v1/admin/keys"),
            admin_key,
            Some((
                "application/json",
                serde_json::json!({ "scope": "bank", "bank": bank, "label": "pi-extension" })
                    .to_string(),
            )),
        )?;
        let api_key = res["key"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("сервис не вернул полный ключ"))?;
        write_config(&root, base, api_key, &bank)?;
        key_status = "выдан";
        if existing.is_some() {
            eprintln!(
                "{}",
                render::meta(
                    "прежний ключ банка действует до отзыва: mnemo admin list-keys / revoke-key",
                    color,
                )
            );
        }
    }

    layout(&root)?;
    ignore_secret(&root)?;
    println!(
        "{}",
        render::ok(&format!("банк {bank}: {bank_status}"), color)
    );
    println!(
        "{}",
        render::ok(
            &format!(
                "расширение: {}\nнавык:      {}\nконфиг:     {} (600, ключ {key_status})",
                root.join(".pi/extensions/mnemo/index.ts").display(),
                root.join(".agents/skills/mnemo/SKILL.md").display(),
                cfg_path.display(),
            ),
            color
        )
    );
    eprintln!(
        "{}",
        render::meta("подсказка: перезапустите pi в этом репозитории", color)
    );
    Ok(())
}

/// Форма `.pi/mnemo.json` — как читает расширение (camelCase).
#[derive(serde::Deserialize)]
struct ProjectConfig {
    #[serde(rename = "baseUrl")]
    base_url: String,
    #[serde(rename = "apiKey")]
    api_key: String,
    bank: String,
}

/// Каталог проекта: явный путь, иначе вверх от cwd (или от позиционного каталога).
fn resolve_root(positional_dir: &str, o: &Opts) -> anyhow::Result<PathBuf> {
    let start = if let Some(d) = &o.dir {
        d.clone()
    } else if positional_dir.is_empty() {
        std::env::current_dir()?
    } else {
        PathBuf::from(positional_dir)
    };
    find_root(&start).ok_or_else(|| {
        anyhow::anyhow!(
            "не найден корень репозитория (.git/.pi) у {}; укажите --dir",
            start.display()
        )
    })
}

/// Директория в аргументе, а не имя банка: слэш, точка или существующий путь.
fn looks_like_path(s: &str) -> bool {
    !s.is_empty() && (s.contains('/') || s.starts_with('.') || Path::new(s).is_dir())
}

/// Корень репозитория: ближайший предок с `.git` или `.pi`.
fn find_root(from: &Path) -> Option<PathBuf> {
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
    fn positional_forms_of_bank_and_dir() {
        // парсер не принимает пустые позиционные: BANK [DIR] разбирается по признаку пути
        // пустая строка как первый аргумент — ошибка использования, не пустой банк
        assert!(Opts::parse("install-ext", &args(&[""])).is_err(), "пустой аргумент — ошибка использования");
        // BANK DIR: директория определяется по признаку пути
        assert!(looks_like_path("~/Projects/chat"));
        assert!(looks_like_path("./sub"));
        assert!(!looks_like_path("chatops"));
    }

    #[test]
    fn layout_writes_embedded_files() {
        let root = tmp("layout");
        layout(&root).unwrap();
        let ext = std::fs::read_to_string(root.join(".pi/extensions/mnemo/index.ts")).unwrap();
        let skill = std::fs::read_to_string(root.join(".agents/skills/mnemo/SKILL.md")).unwrap();
        assert!(ext.contains("mnemo_search"), "расширение зашито в бинарник");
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
