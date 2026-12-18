//! Cotas de uso dos agentes, lidas das próprias CLIs.
//!
//! O `claude -p /usage`, o `agy -p /quota` e a interface local do Codex
//! respondem em modo não interativo, sem turno de modelo e sem gastar cota.
//! Eles informam o percentual de cada janela (5 h e semanal) e quando ela
//! renova; nenhum expõe tokens restantes, então o painel não mostra tokens.

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, TimeZone};
use regex::Regex;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::painel::{
    alinhar, largura_visivel, AMARELO, AZUL, FRACO, MAGENTA, NEGRITO, RESET, VERDE, VERMELHO,
};

/// Leitura mais velha que isso é refeita.
pub const VALIDADE_SEG: i64 = 120;
const LIMITE_COMANDO: Duration = Duration::from_secs(40);
const COL_LARGURA: usize = 34;
const LARGURA_ROTULO: usize = 10;
const LARGURA_CARD: usize = COL_LARGURA * 3 + 6;
const MESES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Janela {
    pub rotulo: String,
    /// Percentual já usado da janela; passa de 100 quando o limite estoura.
    pub usado: u32,
    /// Instante da renovação, em segundos desde a época Unix.
    pub renova: Option<i64>,
    /// Detalhe textual à direita (ex: saldo de créditos); quando ausente, usa o tempo de renovação.
    pub detalhe: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Grupo {
    /// Modelos que dividem as janelas; vazio quando a cota vale para todos.
    pub nome: String,
    pub janelas: Vec<Janela>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Provedor {
    pub grupos: Vec<Grupo>,
    pub erro: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cotas {
    pub claude: Provedor,
    pub antigravity: Provedor,
    /// A assinatura do ChatGPT é a mesma usada pelo Codex.
    pub chatgpt: Provedor,
    pub lido_em: i64,
}

fn provedor_com_erro(erro: String) -> Provedor {
    Provedor {
        grupos: Vec::new(),
        erro: Some(erro),
    }
}

fn iniciar_comando(
    programa: &str,
    args: &[&str],
    cwd: &Path,
    interativo: bool,
) -> Result<Child, String> {
    let home = crate::platform::pasta_usuario()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let candidatos = [
        programa.to_string(),
        format!("{home}/.local/bin/{programa}"),
    ];
    for caminho in &candidatos {
        let tentativa = Command::new(caminho)
            .args(args)
            .current_dir(cwd)
            .stdin(if interativo {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        if let Ok(f) = tentativa {
            return Ok(f);
        }
    }
    Err(format!("{programa} não encontrado"))
}

/// Roda a CLI com prazo; sem ele, uma CLI travada prenderia o painel.
fn executar(programa: &str, args: &[&str], cwd: &Path) -> Result<String, String> {
    let mut filho = iniciar_comando(programa, args, cwd, false)?;

    let inicio = Instant::now();
    loop {
        match filho.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if inicio.elapsed() > LIMITE_COMANDO => {
                let _ = filho.kill();
                let _ = filho.wait();
                return Err(format!("{programa} não respondeu"));
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let saida = filho.wait_with_output().map_err(|e| e.to_string())?;
    if !saida.status.success() {
        let stderr = String::from_utf8_lossy(&saida.stderr);
        let detalhe = stderr
            .lines()
            .rev()
            .find(|linha| !linha.trim().is_empty())
            .map(str::trim)
            .unwrap_or("");
        if detalhe.is_empty() {
            return Err(format!("{programa} falhou ({})", saida.status));
        }
        return Err(format!("{programa}: {detalhe}"));
    }
    Ok(String::from_utf8_lossy(&saida.stdout).into_owned())
}

/// Converte "Oct 29 at 6:10am" ou "7pm" no instante da renovação.
///
/// O `/usage` escreve o horário no fuso do sistema e sem o ano.
fn ler_renovacao_claude(texto: &str, agora: DateTime<Local>) -> Option<i64> {
    let re =
        Regex::new(r"^(?:([A-Z][a-z]{2}) (\d{1,2}) at )?(\d{1,2})(?::(\d{2}))?(am|pm)$").ok()?;
    let c = re.captures(texto.trim())?;
    let mut hora: u32 = c[3].parse().ok()?;
    let minuto: u32 = match c.get(4) {
        Some(m) => m.as_str().parse().ok()?,
        None => 0,
    };
    if hora == 12 {
        hora = 0;
    }
    if &c[5] == "pm" {
        hora += 12;
    }

    let montar = |ano: i32, mes: u32, dia: u32| {
        let data = NaiveDate::from_ymd_opt(ano, mes, dia)?;
        Local
            .from_local_datetime(&data.and_hms_opt(hora, minuto, 0)?)
            .earliest()
    };

    let instante = match (c.get(1), c.get(2)) {
        (Some(m), Some(d)) => {
            let mes = MESES.iter().position(|x| *x == m.as_str())? as u32 + 1;
            let dia: u32 = d.as_str().parse().ok()?;
            let neste_ano = montar(agora.year(), mes, dia)?;
            // Sem ano no texto: data que já passou há mais de um dia é do ano seguinte.
            if neste_ano < agora - TimeDelta::days(1) {
                montar(agora.year() + 1, mes, dia)?
            } else {
                neste_ano
            }
        }
        _ => {
            let hoje = montar(agora.year(), agora.month(), agora.day())?;
            // Só o horário: se já passou hoje, é o de amanhã.
            if hoje <= agora {
                hoje + TimeDelta::days(1)
            } else {
                hoje
            }
        }
    };
    Some(instante.timestamp())
}

fn extrair_renovacao_claude(resto: &str, agora: DateTime<Local>) -> Option<i64> {
    let re_fuso = Regex::new(r"\s*\([^)]*\)\s*$").expect("regex de fuso do /usage");
    let sem_fuso_fim = re_fuso.replace(resto, "");
    let trecho_resets = sem_fuso_fim
        .split('·')
        .map(str::trim)
        .find_map(|parte| parte.strip_prefix("resets "))?;
    let horario = re_fuso.replace(trecho_resets, "");
    ler_renovacao_claude(horario.trim(), agora)
}

/// Lê o texto do `claude -p /usage`.
pub fn ler_claude(texto: &str, agora: DateTime<Local>) -> Provedor {
    let re = Regex::new(
        r"(?m)^Current (session|week \(([^)]+)\)): (\d+)% used((?:\s+·\s+[^\r\n]*|\s+\([^)]*\))*)\s*$",
    )
    .expect("regex do /usage");
    let mut janelas = Vec::new();
    for c in re.captures_iter(texto) {
        let rotulo = match c.get(2).map(|m| m.as_str()) {
            None => "5h".to_string(),
            Some("all models") => "Semana".to_string(),
            Some(modelo) => format!("Semana {modelo}"),
        };
        let usado: u32 = c[3].parse().unwrap_or(100);
        janelas.push(Janela {
            rotulo,
            usado,
            renova: c
                .get(4)
                .and_then(|r| extrair_renovacao_claude(r.as_str(), agora)),
            detalhe: None,
        });
    }
    if janelas.is_empty() {
        return provedor_com_erro("sem percentuais no /usage".to_string());
    }
    Provedor {
        grupos: vec![Grupo {
            nome: String::new(),
            janelas,
        }],
        erro: None,
    }
}

fn nome_contem(nome: &str, termo_minusculo: &str) -> bool {
    nome.to_ascii_lowercase().contains(termo_minusculo)
}

fn eh_argon_isolado(nome: &str) -> bool {
    nome_contem(nome, "argon")
        && !nome.contains("API")
        && !nome_contem(nome, "neon")
        && !nome_contem(nome, "hydrogen")
        && !nome_contem(nome, "flash")
        && !nome_contem(nome, "pro")
}

fn prioridade_grupo_antigravity(nome: &str) -> u8 {
    let argon = nome_contem(nome, "argon");
    let neon = nome_contem(nome, "neon");
    let hydro = nome_contem(nome, "hydrogen");
    let flash = nome_contem(nome, "flash");
    if eh_argon_isolado(nome) {
        0
    } else if argon && (neon || hydro || flash || nome_contem(nome, "pro")) {
        1
    } else if neon && !hydro && !flash {
        2
    } else if neon && hydro && !flash {
        3
    } else if neon && hydro && flash {
        4
    } else if neon && flash {
        5
    } else if hydro && !flash {
        6
    } else if hydro && flash {
        7
    } else if flash {
        8
    } else if nome_contem(nome, "gemini") && !argon && !nome.contains("API") {
        9
    } else if nome_contem(nome, "claude") || nome_contem(nome, "gpt") {
        10
    } else {
        11
    }
}

fn rotulo_grupo_gemini(nome: &str) -> Option<(&'static str, &'static str)> {
    let argon = nome_contem(nome, "argon");
    let neon = nome_contem(nome, "neon");
    let hydro = nome_contem(nome, "hydrogen");
    let flash = nome_contem(nome, "flash");
    if argon && (neon || hydro || flash || nome_contem(nome, "pro")) {
        return Some(("Gemini", "Gemini"));
    }
    match (neon, hydro, flash) {
        (true, false, false) => Some(("Neon", "Neon")),
        (true, true, false) => Some(("Neo/Hy", "Neo/Hyd")),
        (true, true, true) => Some(("N/H/F", "N/H/F")),
        (true, false, true) => Some(("Neo/Fl", "Neo/Fl")),
        (false, true, false) => Some(("Hydro", "Hydro")),
        (false, true, true) => Some(("Hyd/Fl", "Hydro/Fl")),
        (false, false, true) => {
            let fallback = if nome_contem(nome, "pro") {
                "Flash/Pro"
            } else {
                "Flash"
            };
            Some(("Flash", fallback))
        }
        (false, false, false) => {
            if nome_contem(nome, "gemini") && !argon && !nome.contains("API") {
                Some(("Gemini", "Gemini"))
            } else {
                None
            }
        }
    }
}

/// Lê o JSON do `/quota` do Antigravity.
pub fn ler_antigravity(json: &str) -> Provedor {
    let valor: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return provedor_com_erro("resposta do /quota inválida".to_string()),
    };
    let Some(grupos_json) = valor
        .pointer("/command/data/groups")
        .and_then(|g| g.as_array())
    else {
        return provedor_com_erro("sem grupos no /quota".to_string());
    };

    let mut grupos = Vec::new();
    for g in grupos_json {
        let nome_grupo = g.get("name").and_then(|n| n.as_str()).unwrap_or("");
        let descricao = g.get("description").and_then(|d| d.as_str()).unwrap_or("");
        let nome = descricao
            .strip_prefix("Models within this group: ")
            .unwrap_or(nome_grupo)
            .to_string();
        let mut janelas = Vec::new();
        for b in g
            .get("buckets")
            .and_then(|b| b.as_array())
            .into_iter()
            .flatten()
        {
            let fracao = b
                .get("remaining_fraction")
                .and_then(|f| f.as_f64())
                .unwrap_or(0.0);
            let rotulo = match b.get("window").and_then(|w| w.as_str()) {
                Some("weekly") => "Semana".to_string(),
                Some(outra) => outra.to_string(),
                None => "?".to_string(),
            };
            janelas.push(Janela {
                rotulo,
                // O /quota informa a fração livre; o painel mostra a usada, como o
                // `/usage`. Arredonda como o /quota, para os números baterem.
                usado: ((1.0 - fracao) * 100.0).round().clamp(0.0, 100.0) as u32,
                renova: b
                    .get("reset_time")
                    .and_then(|r| r.as_str())
                    .and_then(|r| DateTime::parse_from_rfc3339(r).ok())
                    .map(|d| d.timestamp()),
                detalhe: None,
            });
        }
        // A API não garante a ordem; 5h antes da semana, igual ao `/usage`.
        janelas.sort_by_key(|j| j.rotulo != "5h");
        grupos.push(Grupo { nome, janelas });
    }
    // Mantém Argon no topo seguido por Neon/Hydrogen/Flash e pelos modelos Claude/GPT.
    grupos.sort_by_key(|g| prioridade_grupo_antigravity(&g.nome));
    Provedor { grupos, erro: None }
}

fn rotulo_janela_chatgpt(minutos: Option<i64>, indice: usize) -> String {
    match minutos {
        Some(300) => "5h".to_string(),
        Some(10_080) => "Semana".to_string(),
        Some(m) if m >= 1_440 && m % 1_440 == 0 => {
            let dias = m / 1_440;
            if dias == 1 {
                "1 dia".to_string()
            } else {
                format!("{dias} dias")
            }
        }
        Some(m) if m > 0 && m % 60 == 0 => format!("{}h", m / 60),
        Some(m) if m > 0 => format!("{m} min"),
        Some(_) => "?".to_string(),
        // As duas janelas históricas do Codex são 5 horas e semanal. O
        // fallback mantém o painel útil mesmo se uma versão antiga omitir a duração.
        None if indice == 0 => "5h".to_string(),
        None => "Semana".to_string(),
    }
}

fn grupo_chatgpt(quota: &serde_json::Value, nome: String) -> Option<Grupo> {
    let mut janelas = Vec::new();
    for (indice, campo) in ["primary", "secondary"].iter().enumerate() {
        let Some(janela) = quota.get(campo) else {
            continue;
        };
        let Some(usado) = janela
            .get("usedPercent")
            .or_else(|| janela.get("used_percent"))
            .and_then(|u| u.as_f64())
        else {
            continue;
        };
        janelas.push(Janela {
            rotulo: rotulo_janela_chatgpt(
                janela
                    .get("windowDurationMins")
                    .or_else(|| janela.get("window_minutes"))
                    .and_then(|m| m.as_i64()),
                indice,
            ),
            usado: usado.round().clamp(0.0, 100.0) as u32,
            // A interface do Codex entrega timestamp Unix em segundos.
            renova: janela
                .get("resetsAt")
                .or_else(|| janela.get("resets_at"))
                .and_then(|r| r.as_i64()),
            detalhe: None,
        });
    }
    if janelas.is_empty() {
        return None;
    }
    janelas.sort_by_key(|j| j.rotulo != "5h");
    Some(Grupo { nome, janelas })
}

/// Lê a resposta de `account/rateLimits/read` da CLI do Codex.
///
/// São os limites disponíveis ao Codex na conta ChatGPT conectada.
pub fn ler_chatgpt(json: &str) -> Provedor {
    let valor: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return provedor_com_erro("resposta do Codex inválida".to_string()),
    };
    // A CLI emite JSON-RPC, mas aceitar a resposta interna facilita o teste e
    // tolera uma futura opção que entregue apenas o resultado.
    let resultado = valor.get("result").unwrap_or(&valor);
    if let Some(erro) = valor.pointer("/error/message").and_then(|e| e.as_str()) {
        return provedor_com_erro(format!("Codex: {erro}"));
    }
    let mut grupos = Vec::new();
    if let Some(por_limite) = resultado
        .get("rateLimitsByLimitId")
        .and_then(|limites| limites.as_object())
    {
        let mut limites: Vec<_> = por_limite.iter().collect();
        limites.sort_by_key(|(id, _)| *id);
        for (id, quota) in limites {
            let nome = quota
                .get("limitName")
                .and_then(|n| n.as_str())
                .map(String::from)
                .unwrap_or_else(|| {
                    if id == "codex" {
                        "ChatGPT / Codex".to_string()
                    } else {
                        id.to_string()
                    }
                });
            if let Some(grupo) = grupo_chatgpt(quota, nome) {
                grupos.push(grupo);
            }
        }
    }
    if grupos.is_empty() {
        if let Some(quota) = resultado
            .get("rateLimits")
            .or_else(|| resultado.get("rate_limits"))
        {
            if let Some(grupo) = grupo_chatgpt(quota, "ChatGPT / Codex".to_string()) {
                grupos.push(grupo);
            }
        }
    }
    if grupos.is_empty() {
        return provedor_com_erro("sem cotas na resposta do Codex".to_string());
    }
    if grupos.len() == 1 {
        // O cabeçalho do card já identifica a cota compartilhada.
        grupos[0].nome.clear();
    }
    Provedor { grupos, erro: None }
}

fn buscar_claude(cwd: &Path) -> Provedor {
    // Sem as configurações do usuário, a consulta não dispara hooks e não grava sessão.
    let args = [
        "-p",
        "/usage",
        "--setting-sources",
        "project,local",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--output-format",
        "json",
    ];
    match executar("claude", &args, cwd) {
        Ok(saida) => {
            let resultado = serde_json::from_str::<serde_json::Value>(&saida)
                .ok()
                .and_then(|v| v.get("result").and_then(|r| r.as_str()).map(String::from))
                .unwrap_or(saida);
            ler_claude(&resultado, Local::now())
        }
        Err(e) => provedor_com_erro(e),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigCreditosGcp {
    pub ativo: bool,
    pub total: f64,
    pub usado_inicial: f64,
    pub moeda: String,
    pub cotacao_usd: f64,
    pub data_inicio: i64,
}

impl ConfigCreditosGcp {
    pub fn de_json(bloco: Option<&serde_json::Value>) -> Option<ConfigCreditosGcp> {
        let b = bloco?;
        if b.get("ativo").and_then(|a| a.as_bool()) == Some(false) {
            return None;
        }
        let total = b.get("total").and_then(|t| t.as_f64()).unwrap_or(413.28);
        let usado_inicial = b
            .get("usado_inicial")
            .and_then(|u| u.as_f64())
            .unwrap_or(14.69);
        let moeda = b
            .get("moeda")
            .and_then(|m| m.as_str())
            .unwrap_or("R$")
            .to_string();
        let cotacao_usd = b
            .get("cotacao_usd")
            .and_then(|c| c.as_f64())
            .unwrap_or(5.871);
        let data_inicio = b
            .get("data_inicio")
            .and_then(|d| d.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp())
            .unwrap_or(0);

        Some(ConfigCreditosGcp {
            ativo: true,
            total,
            usado_inicial,
            moeda,
            cotacao_usd,
            data_inicio,
        })
    }
}

pub fn calcular_gasto_argon_incremental(
    pasta_brain: &Path,
    desde_timestamp: i64,
    cotacao_usd: f64,
) -> f64 {
    let Ok(entries) = fs::read_dir(pasta_brain) else {
        return 0.0;
    };

    let mut total_in: u64 = 0;
    let mut total_out: u64 = 0;
    let mut total_cache: u64 = 0;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let transcript = path
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");

        if let Ok(meta) = fs::metadata(&transcript) {
            if let Ok(modificado) = meta.modified() {
                let ts = modificado
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                if ts < desde_timestamp {
                    continue;
                }
            }
        } else {
            continue;
        }

        let Ok(arquivo) = fs::File::open(&transcript) else {
            continue;
        };
        let leitor = BufReader::new(arquivo);
        for linha in leitor.lines().map_while(Result::ok) {
            if !linha.contains("\"PLANNER_RESPONSE\"") {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&linha) {
                if let Some(created) = v.get("created_at").and_then(|c| c.as_str()) {
                    if let Ok(dt) = DateTime::parse_from_rfc3339(created) {
                        if dt.timestamp() < desde_timestamp {
                            continue;
                        }
                    }
                }
                total_in += v.get("input_tokens").and_then(|t| t.as_u64()).unwrap_or(0);
                total_out += v.get("output_tokens").and_then(|t| t.as_u64()).unwrap_or(0);
                total_cache += v
                    .get("cache_read_tokens")
                    .and_then(|t| t.as_u64())
                    .unwrap_or(0);
            }
        }
    }

    let custo_usd = (total_in as f64 / 1_000_000.0 * 1.25)
        + (total_out as f64 / 1_000_000.0 * 5.0)
        + (total_cache as f64 / 1_000_000.0 * 0.065);

    custo_usd * cotacao_usd
}

pub fn criar_grupo_creditos_gcp(cfg: &ConfigCreditosGcp, gasto_incremental: f64) -> Grupo {
    let usado_total = cfg.usado_inicial + gasto_incremental;
    let disponivel = (cfg.total - usado_total).max(0.0);
    let pct_usado = if cfg.total > 0.0 {
        ((usado_total / cfg.total) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u32
    } else {
        100
    };

    let texto_livre = format!("{} {:.2} livre", cfg.moeda, disponivel).replace('.', ",");
    let detalhe = if texto_livre.chars().count() <= 15 {
        texto_livre
    } else {
        let texto_curto = format!("{} {:.1} livre", cfg.moeda, disponivel).replace('.', ",");
        if texto_curto.chars().count() <= 15 {
            texto_curto
        } else {
            let texto_int = format!("{} {:.0} livre", cfg.moeda, disponivel);
            texto_int.chars().take(15).collect()
        }
    };

    Grupo {
        nome: "Gemini 4 Argon (API GCP)".to_string(),
        janelas: vec![Janela {
            rotulo: "Créditos".to_string(),
            usado: pct_usado,
            renova: None,
            detalhe: Some(detalhe),
        }],
    }
}

fn buscar_antigravity(base: &Path, cwd: &Path) -> Provedor {
    let mut prov = match executar("agy", &["-p", "/quota", "--output-format", "json"], cwd) {
        Ok(saida) => ler_antigravity(&saida),
        Err(e) => provedor_com_erro(e),
    };

    let cfg_json = crate::gemini_api::ler_config_json(base);
    let usa_api_gemini_explicito = cfg_json
        .as_ref()
        .and_then(|v| v.get("api_gemini"))
        .is_some();

    let mut usou_creditos_legado = false;
    if !usa_api_gemini_explicito {
        if let Some(cfg_creditos) =
            ConfigCreditosGcp::de_json(cfg_json.as_ref().and_then(|v| v.get("creditos_gcp")))
        {
            usou_creditos_legado = true;
            let gasto_incremental = crate::platform::pasta_usuario()
                .map(|h| h.join(".gemini").join("antigravity-cli").join("brain"))
                .map(|p| {
                    calcular_gasto_argon_incremental(
                        &p,
                        cfg_creditos.data_inicio,
                        cfg_creditos.cotacao_usd,
                    )
                })
                .unwrap_or(0.0);

            let grupo = criar_grupo_creditos_gcp(&cfg_creditos, gasto_incremental);
            if prov.grupos.is_empty() {
                prov.erro = None;
            }
            if let Some(pos) = prov.grupos.iter().position(|g| g.nome.contains("Argon")) {
                prov.grupos.insert(pos + 1, grupo);
            } else {
                prov.grupos.insert(0, grupo);
            }
        }
    }

    if !usou_creditos_legado {
        if let Some(grupo_api) = crate::gemini_api::consultar_grupo_api_gemini(base, Local::now()) {
            if prov.grupos.is_empty() {
                prov.erro = None;
            }
            prov.grupos.push(grupo_api);
        }
    }

    prov
}

/// Mantém stdin aberto até a resposta e completa o handshake antes da consulta.
/// Nenhuma thread/conversa ou turno de modelo é criado.
fn consultar_cotas_codex(mut filho: Child, limite: Duration) -> Result<String, String> {
    let (envio, respostas) = mpsc::channel();
    let stdout = filho.stdout.take().expect("stdout redirecionado");
    let leitor = thread::spawn(move || {
        for linha in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(valor) = serde_json::from_str::<serde_json::Value>(&linha) {
                if envio.send(valor).is_err() {
                    break;
                }
            }
        }
    });
    let mut stderr = filho.stderr.take().expect("stderr redirecionado");
    // Drena os logs para que um pipe cheio não trave o protocolo.
    let erros = thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
    let resultado = (|| {
        let mut entrada = filho.stdin.take().ok_or("Codex sem entrada JSON-RPC")?;
        let inicio = Instant::now();
        let mut enviar = |mensagem: serde_json::Value| {
            writeln!(entrada, "{mensagem}").map_err(|e| e.to_string())
        };
        let receber = |id: i64| -> Result<serde_json::Value, String> {
            loop {
                let restante = limite.saturating_sub(inicio.elapsed());
                if restante.is_zero() {
                    return Err("Codex não respondeu a tempo".to_string());
                }
                let resposta = respostas.recv_timeout(restante).map_err(|e| match e {
                    mpsc::RecvTimeoutError::Timeout => "Codex não respondeu a tempo".to_string(),
                    mpsc::RecvTimeoutError::Disconnected => {
                        "Codex encerrou sem responder".to_string()
                    }
                })?;
                if resposta.get("id").and_then(|v| v.as_i64()) == Some(id) {
                    if let Some(erro) = resposta.get("error") {
                        return Err(format!(
                            "Codex: {}",
                            erro.get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("falha na consulta")
                        ));
                    }
                    return Ok(resposta);
                }
            }
        };
        enviar(
            serde_json::json!({"id": 1, "method": "initialize", "params": {
                "clientInfo": {"name": "voz", "version": "0.2.0"}
            }}),
        )?;
        receber(1)?;
        enviar(serde_json::json!({"method": "initialized", "params": {}}))?;
        enviar(serde_json::json!({"id": 2, "method": "account/rateLimits/read"}))?;
        Ok(receber(2)?.to_string())
    })();
    // Encerra e recolhe apenas o processo de consulta, inclusive em caso de erro.
    let _ = filho.kill();
    let _ = filho.wait();
    let _ = leitor.join();
    let _ = erros.join();
    resultado
}

fn buscar_chatgpt(cwd: &Path) -> Provedor {
    match iniciar_comando("codex", &["app-server", "--listen", "stdio://"], cwd, true)
        .and_then(|filho| consultar_cotas_codex(filho, LIMITE_COMANDO))
    {
        Ok(saida) => ler_chatgpt(&saida),
        Err(e) => provedor_com_erro(e),
    }
}

fn arquivo_cache(base: &Path) -> std::path::PathBuf {
    base.join("estado").join("cache-cotas.json")
}

fn provedor_para_json(p: &Provedor) -> serde_json::Value {
    serde_json::json!({
        "erro": p.erro,
        "grupos": p.grupos.iter().map(|g| serde_json::json!({
            "nome": g.nome,
            "janelas": g.janelas.iter().map(|j| serde_json::json!({
                "rotulo": j.rotulo,
                "usado": j.usado,
                "renova": j.renova,
                "detalhe": j.detalhe,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

fn provedor_de_json(v: &serde_json::Value) -> Option<Provedor> {
    // Caches gravados antes da remoção do fallback de histórico não devem manter serviço inativo visível.
    if v.get("historico_em").and_then(|h| h.as_i64()).is_some() {
        return None;
    }
    let mut grupos = Vec::new();
    for g in v.get("grupos")?.as_array()? {
        let mut janelas = Vec::new();
        for j in g.get("janelas")?.as_array()? {
            janelas.push(Janela {
                rotulo: j.get("rotulo")?.as_str()?.to_string(),
                usado: j.get("usado")?.as_u64()? as u32,
                renova: j.get("renova").and_then(|r| r.as_i64()),
                detalhe: j.get("detalhe").and_then(|d| d.as_str()).map(String::from),
            });
        }
        grupos.push(Grupo {
            nome: g.get("nome")?.as_str()?.to_string(),
            janelas,
        });
    }
    Some(Provedor {
        grupos,
        erro: v.get("erro").and_then(|e| e.as_str()).map(String::from),
    })
}

fn salvar_cache(base: &Path, cotas: &Cotas) {
    let valor = serde_json::json!({
        "lido_em": cotas.lido_em,
        "claude": provedor_para_json(&cotas.claude),
        "antigravity": provedor_para_json(&cotas.antigravity),
        "chatgpt": provedor_para_json(&cotas.chatgpt),
    });
    if let Ok(texto) = serde_json::to_string_pretty(&valor) {
        let _ = fs::create_dir_all(base.join("estado"));
        let _ = fs::write(arquivo_cache(base), texto);
    }
}

/// Última leitura gravada em disco; outro painel aberto também a atualiza.
pub fn ler_cache(base: &Path) -> Option<Cotas> {
    let texto = fs::read_to_string(arquivo_cache(base)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&texto).ok()?;
    Some(Cotas {
        lido_em: v.get("lido_em")?.as_i64()?,
        claude: provedor_de_json(v.get("claude")?)?,
        antigravity: provedor_de_json(v.get("antigravity")?)?,
        chatgpt: provedor_de_json(v.get("chatgpt")?)?,
    })
}

fn provedor_ativo(p: &Provedor) -> bool {
    p.erro.is_none() && !p.grupos.is_empty()
}

pub fn fresca(base: &Path, cotas: &Cotas) -> bool {
    let algum_ativo = provedor_ativo(&cotas.claude)
        || provedor_ativo(&cotas.antigravity)
        || provedor_ativo(&cotas.chatgpt);
    if !algum_ativo || Local::now().timestamp() - cotas.lido_em >= VALIDADE_SEG {
        return false;
    }
    if let Ok(cfg_texto) = fs::read_to_string(base.join("config.json")) {
        if let Ok(cfg_json) = serde_json::from_str::<serde_json::Value>(&cfg_texto) {
            let api_gemini = cfg_json.get("api_gemini");
            if api_gemini.is_none()
                && ConfigCreditosGcp::de_json(cfg_json.get("creditos_gcp")).is_some()
            {
                let tem_creditos = cotas
                    .antigravity
                    .grupos
                    .iter()
                    .any(|g| g.nome.contains("Argon (API GCP)"));
                if !tem_creditos {
                    return false;
                }
            }
            if let Some(bloco) = api_gemini {
                let cfg = crate::gemini_api::ConfigApiGemini::de_json(Some(bloco));
                let presente = cotas
                    .antigravity
                    .grupos
                    .iter()
                    .any(|g| g.nome == "API" || g.nome == "Gemini API");
                if cfg.ativo == Some(false) && presente {
                    return false;
                }
                if cfg.ativo != Some(false)
                    && !presente
                    && crate::gemini_api::deve_estar_ativo(base)
                {
                    return false;
                }
            }
        }
    }
    true
}

/// Consulta as três CLIs em paralelo e grava o resultado.
pub fn atualizar(base: &Path) -> Cotas {
    let cwd = base.join("estado");
    let _ = fs::create_dir_all(&cwd);
    let (claude, antigravity, chatgpt) = thread::scope(|s| {
        let c = s.spawn(|| buscar_claude(&cwd));
        let a = s.spawn(|| buscar_antigravity(base, &cwd));
        let g = s.spawn(|| buscar_chatgpt(&cwd));
        (
            c.join()
                .unwrap_or_else(|_| provedor_com_erro("falha interna".to_string())),
            a.join()
                .unwrap_or_else(|_| provedor_com_erro("falha interna".to_string())),
            g.join()
                .unwrap_or_else(|_| provedor_com_erro("falha interna".to_string())),
        )
    });
    let cotas = Cotas {
        claude,
        antigravity,
        chatgpt,
        lido_em: Local::now().timestamp(),
    };
    salvar_cache(base, &cotas);
    cotas
}

/// Usa o cache se ainda vale; senão consulta de novo.
pub fn obter(base: &Path) -> Cotas {
    match ler_cache(base) {
        Some(mut c) if fresca(base, &c) => {
            crate::gemini_api::atualizar_grupo_no_provedor(base, &mut c.antigravity, Local::now());
            c
        }
        _ => atualizar(base),
    }
}

#[allow(dead_code)]
fn formatar_renovacao(renova: i64, agora: DateTime<Local>) -> String {
    let Some(quando) = Local.timestamp_opt(renova, 0).single() else {
        return String::new();
    };
    if quando <= agora {
        "já renovou".to_string()
    } else if quando.date_naive() == agora.date_naive() {
        quando.format("%H:%M").to_string()
    } else {
        quando.format("%d/%m %H:%M").to_string()
    }
}

fn cor_nivel(usado: u32) -> &'static str {
    if usado <= 50 {
        VERDE
    } else if usado <= 80 {
        AMARELO
    } else {
        VERMELHO
    }
}

fn formatar_renovacao_curta(renova: i64, agora: DateTime<Local>) -> String {
    let Some(quando) = Local.timestamp_opt(renova, 0).single() else {
        return String::new();
    };
    if quando <= agora {
        "renov".to_string()
    } else if quando.date_naive() == agora.date_naive() {
        quando.format("%H:%M").to_string()
    } else {
        quando.format("%d/%m").to_string()
    }
}

fn barra(usado: u32) -> String {
    let cheio = (usado.min(100) as usize * 8) / 100;
    let cor = cor_nivel(usado);
    format!(
        "{cor}[{}{RESET}{}{cor}]{RESET}",
        "█".repeat(cheio),
        "░".repeat(8 - cheio)
    )
}

fn linha(conteudo: &str) -> String {
    format!("│ {} │", alinhar(conteudo, LARGURA_CARD))
}

fn cabecalho_coluna(nome: &str, cor: &str, largura: usize) -> String {
    let esquerda = format!("{NEGRITO}{cor}{nome}{RESET}");
    let legenda = "% usado";
    let vis_esq = largura_visivel(&esquerda);
    let vis_leg = legenda.chars().count();
    let espaco = largura.saturating_sub(vis_esq + vis_leg);
    format!("{esquerda}{}{FRACO}{legenda}{RESET}", " ".repeat(espaco))
}

fn format_item_coluna(rotulo: &str, j: &Janela, agora: DateTime<Local>) -> String {
    // Abrevia também rótulos já gravados no cache, como "Semana Fable".
    let mut rotulo = match rotulo.strip_prefix("Semana ") {
        Some(modelo) => format!("{modelo} Sem"),
        None => rotulo.to_string(),
    };
    if rotulo.chars().count() > LARGURA_ROTULO {
        rotulo = rotulo.chars().take(LARGURA_ROTULO - 1).collect();
        rotulo.push('…');
    }
    let mut direita = match &j.detalhe {
        Some(d) => {
            let sem_sufixo = d.strip_suffix(" livre").unwrap_or(d);
            if sem_sufixo.chars().count() <= 7 {
                sem_sufixo.to_string()
            } else if let Some(pos) = sem_sufixo.find(',') {
                sem_sufixo[..pos].trim().to_string()
            } else if let Some(pos) = sem_sufixo.find('.') {
                sem_sufixo[..pos].trim().to_string()
            } else {
                sem_sufixo.to_string()
            }
        }
        None => j
            .renova
            .map(|r| format!("↻ {}", formatar_renovacao_curta(r, agora)))
            .unwrap_or_default(),
    };
    if direita.chars().count() > 7 {
        direita = direita.chars().take(7).collect();
    }
    let espaco_dir = format!("{:<7}", direita);
    format!(
        "{:<LARGURA_ROTULO$} {} {}{:>3}%{RESET} {FRACO}{espaco_dir}{RESET}",
        rotulo,
        barra(j.usado),
        cor_nivel(j.usado),
        j.usado
    )
}

fn format_item_texto(rotulo: &str, texto: &str) -> String {
    let mut r = rotulo.to_string();
    if r.chars().count() > LARGURA_ROTULO {
        r = r.chars().take(LARGURA_ROTULO - 1).collect();
        r.push('…');
    }
    let max_texto = COL_LARGURA.saturating_sub(LARGURA_ROTULO + 1);
    let limpo: String = texto.chars().take(max_texto).collect();
    if let Some((valor, resto)) = limpo.split_once(" · ") {
        format!(
            "{:<LARGURA_ROTULO$} {VERDE}{valor}{RESET} {FRACO}· {resto}{RESET}",
            r
        )
    } else {
        format!("{:<LARGURA_ROTULO$} {FRACO}{limpo}{RESET}", r)
    }
}

fn linha_erro(erro: &str) -> String {
    let curto: String = erro.chars().take(COL_LARGURA).collect();
    format!("{FRACO}{curto:<largura$}{RESET}", largura = COL_LARGURA)
}

fn colunas_simples(p: &Provedor, agora: DateTime<Local>) -> Vec<String> {
    if let Some(erro) = &p.erro {
        return vec![linha_erro(erro)];
    }
    let mut linhas = Vec::new();
    for g in &p.grupos {
        for j in &g.janelas {
            linhas.push(format_item_coluna(&j.rotulo, j, agora));
        }
    }
    linhas
}

fn adicionar_janelas_grupo(
    linhas: &mut Vec<String>,
    grupo: &Grupo,
    prefixo: &str,
    fallback: &str,
    agora: DateTime<Local>,
) {
    let j_5h = grupo.janelas.iter().find(|j| j.rotulo == "5h");
    let j_sem = grupo.janelas.iter().find(|j| j.rotulo == "Semana");
    if let Some(j) = j_5h {
        linhas.push(format_item_coluna(&format!("{prefixo} 5h"), j, agora));
    }
    if let Some(j) = j_sem {
        linhas.push(format_item_coluna(&format!("{prefixo} Sem"), j, agora));
    }
    if j_5h.is_none() && j_sem.is_none() {
        if let Some(j) = grupo.janelas.first() {
            linhas.push(format_item_coluna(fallback, j, agora));
        }
    }
}

fn colunas_antigravity(p: &Provedor, agora: DateTime<Local>) -> Vec<String> {
    if let Some(erro) = &p.erro {
        return vec![linha_erro(erro)];
    }
    let mut linhas = Vec::new();

    // 1. Argon Assinatura (somente quando vier em grupo isolado)
    if let Some(g_argon) = p.grupos.iter().find(|g| eh_argon_isolado(&g.nome)) {
        adicionar_janelas_grupo(&mut linhas, g_argon, "Argon", "Argon Sem", agora);
    }

    // 2. Argon API (legado)
    if let Some(g_api) = p
        .grupos
        .iter()
        .find(|g| g.nome.contains("Argon") && g.nome.contains("API"))
    {
        if let Some(j) = g_api.janelas.first() {
            linhas.push(format_item_coluna("Argon API", j, agora));
        }
    }

    // 3. Grupos Gemini (unificado com Argon, Neon, Hydrogen, Flash e combinações)
    let mut grupos_gemini: Vec<(&Grupo, &str, &str)> = p
        .grupos
        .iter()
        .filter(|g| !eh_argon_isolado(&g.nome) && !g.nome.contains("API"))
        .filter_map(|g| {
            rotulo_grupo_gemini(&g.nome).map(|(prefixo, fallback)| (g, prefixo, fallback))
        })
        .collect();
    grupos_gemini.sort_by_key(|(g, _, _)| prioridade_grupo_antigravity(&g.nome));
    for (g, prefixo, fallback) in grupos_gemini {
        adicionar_janelas_grupo(&mut linhas, g, prefixo, fallback, agora);
    }

    // 4. Claude / GPT
    if let Some(g_claude) = p
        .grupos
        .iter()
        .find(|g| nome_contem(&g.nome, "claude") || nome_contem(&g.nome, "gpt"))
    {
        let j = g_claude
            .janelas
            .iter()
            .find(|j| j.rotulo == "Semana")
            .or_else(|| g_claude.janelas.first());
        if let Some(j) = j {
            linhas.push(format_item_coluna("Claude/GPT", j, agora));
        }
    }

    // 5. API (uso local via agy -api)
    if let Some(g_api) = p
        .grupos
        .iter()
        .find(|g| g.nome == "API" || g.nome == "Gemini API")
    {
        if let Some(j) = g_api.janelas.first() {
            if j.rotulo == "Gasto" || j.rotulo == "Grátis" {
                linhas.push(format_item_texto("API", j.detalhe.as_deref().unwrap_or("")));
            } else {
                linhas.push(format_item_coluna("API", j, agora));
            }
        }
    }

    // Fallback para outros grupos desconhecidos
    for g in &p.grupos {
        let eh_conhecido = eh_argon_isolado(&g.nome)
            || g.nome.contains("API")
            || rotulo_grupo_gemini(&g.nome).is_some()
            || nome_contem(&g.nome, "claude")
            || nome_contem(&g.nome, "gpt");
        if !eh_conhecido && !g.nome.is_empty() {
            if let Some(j) = g.janelas.first() {
                let rotulo: String = g.nome.chars().take(10).collect();
                linhas.push(format_item_coluna(&rotulo, j, agora));
            }
        }
    }

    linhas
}

#[allow(dead_code)]
fn linhas_provedor(p: &Provedor, agora: DateTime<Local>) -> Vec<String> {
    colunas_simples(p, agora)
        .into_iter()
        .map(|l| linha(&l))
        .collect()
}

fn card_mensagem(mensagem: &str) -> Vec<String> {
    let borda = "─".repeat(COL_LARGURA);
    vec![
        format!("╭─{borda}─╮"),
        format!(
            "│ {} │",
            alinhar(&format!("{FRACO}{mensagem}{RESET}"), COL_LARGURA)
        ),
        format!("╰─{borda}─╯"),
    ]
}

/// Card de cotas dos agentes em colunas dinâmicas conforme serviços ativos.
pub fn renderizar_card(cotas: Option<&Cotas>, agora: DateTime<Local>) -> Vec<String> {
    let Some(c) = cotas else {
        return card_mensagem("Lendo as cotas dos agentes…");
    };

    let mut colunas: Vec<(&str, &str, Vec<String>)> = Vec::new();
    if provedor_ativo(&c.claude) {
        colunas.push(("Claude Code", MAGENTA, colunas_simples(&c.claude, agora)));
    }
    if provedor_ativo(&c.antigravity) {
        colunas.push((
            "Antigravity",
            AZUL,
            colunas_antigravity(&c.antigravity, agora),
        ));
    }
    if provedor_ativo(&c.chatgpt) {
        colunas.push(("ChatGPT / Codex", VERDE, colunas_simples(&c.chatgpt, agora)));
    }

    if colunas.is_empty() {
        return card_mensagem("Nenhum serviço ativo no momento.");
    }

    let bordas: Vec<String> = (0..colunas.len())
        .map(|_| "─".repeat(COL_LARGURA))
        .collect();
    let cabecalhos: Vec<String> = colunas
        .iter()
        .map(|(nome, cor, _)| cabecalho_coluna(nome, cor, COL_LARGURA))
        .collect();

    let mut linhas = vec![
        format!("╭─{}─╮", bordas.join("─┬─")),
        format!("│ {} │", cabecalhos.join(" │ ")),
        format!("├─{}─┤", bordas.join("─┼─")),
    ];

    let linhas_cols: Vec<Vec<String>> = colunas.into_iter().map(|(_, _, l)| l).collect();
    let total_linhas = linhas_cols.iter().map(Vec::len).max().unwrap_or(0).max(1);

    for i in 0..total_linhas {
        let celulas: Vec<String> = linhas_cols
            .iter()
            .map(|col| alinhar(col.get(i).map(String::as_str).unwrap_or(""), COL_LARGURA))
            .collect();
        linhas.push(format!("│ {} │", celulas.join(" │ ")));
    }
    linhas.push(format!("╰─{}─╯", bordas.join("─┴─")));
    linhas
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn em(ano: i32, mes: u32, dia: u32, hora: u32, minuto: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(ano, mes, dia, hora, minuto, 0)
            .unwrap()
    }

    const USAGE: &str = "You are currently using your subscription to power your Claude Code usage

Current session: 100% used · resets Oct 29 at 6:10am (America/Sao_Paulo)
Current week (all models): 65% used · resets Nov 3 at 7pm (America/Sao_Paulo)

What's contributing to your usage?";

    const QUOTA: &str = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
        {"name":"Gemini Models","description":"Models within this group: Gemini Flash, Gemini Pro","buckets":[
            {"window":"weekly","remaining_fraction":0.8187,"reset_time":"2026-11-04T16:30:22Z"},
            {"window":"5h","remaining_fraction":0.4311,"reset_time":"2026-10-29T07:30:22Z"}]},
        {"name":"Claude and GPT models","description":"Models within this group: Claude Opus, Claude Sonnet, GPT-OSS","buckets":[
            {"window":"5h","remaining_fraction":0,"reset_time":"2026-10-29T07:29:08Z"}]},
        {"name":"Gemini 4 Argon","description":"For paid Pro plans, Argon quota is separate.","buckets":[
            {"window":"weekly","remaining_fraction":0,"reset_time":"2026-11-04T16:36:14Z"}]}]}}}"#;

    const CHATGPT: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"rateLimits":{"primary":{"usedPercent":42,"windowDurationMins":300,"resetsAt":1793261400},"secondary":{"usedPercent":71,"windowDurationMins":10080,"resetsAt":1793628000}},"rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":42,"windowDurationMins":300,"resetsAt":1793261400},"secondary":{"usedPercent":71,"windowDurationMins":10080,"resetsAt":1793628000}}}}}"#;

    const CHATGPT_SNAKE_CASE: &str = r#"{"rate_limits":{"primary":{"used_percent":52.0,"window_minutes":43200,"resets_at":1796145972},"secondary":null}}"#;

    #[test]
    fn test_ler_claude_le_percentual_usado() {
        let p = ler_claude(USAGE, em(2026, 10, 29, 4, 20));
        assert_eq!(p.erro, None);
        let j = &p.grupos[0].janelas;
        assert_eq!(j.len(), 2);
        assert_eq!((j[0].rotulo.as_str(), j[0].usado), ("5h", 100));
        assert_eq!(j[0].renova, Some(em(2026, 10, 29, 6, 10).timestamp()));
        assert_eq!((j[1].rotulo.as_str(), j[1].usado), ("Semana", 65));
        assert_eq!(j[1].renova, Some(em(2026, 11, 3, 19, 0).timestamp()));
    }

    #[test]
    fn test_ler_claude_com_tempo_decorrido_e_sem_resets() {
        let usage_novo = "You are currently using your subscription to power your Claude Code usage

Current session: 5% used · 21m of 5h · resets Dec 18 at 2:10pm (America/Sao_Paulo)
Current week (all models): 1% used · day 3 of 7 · resets Dec 22 at 7pm (America/Sao_Paulo)
Current week (Sonnet only): 12% used · day 3 of 7 (America/Sao_Paulo)";

        let agora = em(2026, 12, 18, 9, 30);
        let p = ler_claude(usage_novo, agora);
        assert_eq!(p.erro, None);
        assert!(provedor_ativo(&p));

        let j = &p.grupos[0].janelas;
        assert_eq!(j.len(), 3);
        assert_eq!((j[0].rotulo.as_str(), j[0].usado), ("5h", 5));
        assert_eq!(j[0].renova, Some(em(2026, 12, 18, 14, 10).timestamp()));
        assert_eq!((j[1].rotulo.as_str(), j[1].usado), ("Semana", 1));
        assert_eq!(j[1].renova, Some(em(2026, 12, 22, 19, 0).timestamp()));
        assert_eq!(
            (j[2].rotulo.as_str(), j[2].usado),
            ("Semana Sonnet only", 12)
        );
        assert_eq!(j[2].renova, None);
    }

    #[test]
    fn test_ler_claude_sem_percentuais_vira_erro() {
        let p = ler_claude("Not logged in", em(2026, 10, 29, 4, 20));
        assert!(p.erro.is_some());
        assert!(p.grupos.is_empty());
    }

    #[test]
    fn test_renovacao_claude_vira_o_ano() {
        let agora = em(2026, 12, 30, 10, 0);
        let r = ler_renovacao_claude("Jan 2 at 9am", agora);
        assert_eq!(r, Some(em(2027, 1, 2, 9, 0).timestamp()));
    }

    #[test]
    fn test_renovacao_claude_so_horario() {
        assert_eq!(
            ler_renovacao_claude("6:10am", em(2026, 10, 29, 5, 0)),
            Some(em(2026, 10, 29, 6, 10).timestamp())
        );
        assert_eq!(
            ler_renovacao_claude("6:10am", em(2026, 10, 29, 7, 0)),
            Some(em(2026, 10, 30, 6, 10).timestamp())
        );
        assert_eq!(
            ler_renovacao_claude("12pm", em(2026, 10, 29, 7, 0)),
            Some(em(2026, 10, 29, 12, 0).timestamp())
        );
        assert_eq!(
            ler_renovacao_claude("12am", em(2026, 10, 29, 7, 0)),
            Some(em(2026, 10, 30, 0, 0).timestamp())
        );
    }

    #[test]
    fn test_ler_antigravity_ordena_e_nomeia_grupos() {
        let p = ler_antigravity(QUOTA);
        assert_eq!(p.erro, None);
        let nomes: Vec<&str> = p.grupos.iter().map(|g| g.nome.as_str()).collect();
        assert_eq!(
            nomes,
            [
                "Gemini 4 Argon",
                "Gemini Flash, Gemini Pro",
                "Claude Opus, Claude Sonnet, GPT-OSS"
            ]
        );
        let gemini = &p.grupos[1].janelas;
        assert_eq!((gemini[0].rotulo.as_str(), gemini[0].usado), ("5h", 57));
        assert_eq!((gemini[1].rotulo.as_str(), gemini[1].usado), ("Semana", 18));
        assert_eq!(
            gemini[0].renova,
            Some(
                DateTime::parse_from_rfc3339("2026-10-29T07:30:22Z")
                    .unwrap()
                    .timestamp()
            )
        );
    }

    #[test]
    fn test_ler_antigravity_invalido_vira_erro() {
        assert!(ler_antigravity("não é json").erro.is_some());
        assert!(ler_antigravity("{}").erro.is_some());
    }

    #[test]
    fn test_ler_chatgpt_le_cota_compartilhada_com_codex() {
        let p = ler_chatgpt(CHATGPT);
        assert_eq!(p.erro, None);
        assert_eq!(p.grupos.len(), 1);
        assert!(p.grupos[0].nome.is_empty());
        let j = &p.grupos[0].janelas;
        assert_eq!((j[0].rotulo.as_str(), j[0].usado), ("5h", 42));
        assert_eq!(j[0].renova, Some(1_793_261_400));
        assert_eq!((j[1].rotulo.as_str(), j[1].usado), ("Semana", 71));
        assert_eq!(j[1].renova, Some(1_793_628_000));
    }

    #[test]
    fn test_ler_chatgpt_sem_secundaria() {
        let p =
            ler_chatgpt(r#"{"rateLimits":{"primary":{"usedPercent":4,"windowDurationMins":300}}}"#);
        assert_eq!(p.erro, None);
        assert_eq!(p.grupos[0].janelas.len(), 1);
        assert_eq!(p.grupos[0].janelas[0].rotulo, "5h");
    }

    #[test]
    fn test_ler_chatgpt_aceita_campos_snake_case() {
        let p = ler_chatgpt(CHATGPT_SNAKE_CASE);
        assert_eq!(p.erro, None);
        let j = &p.grupos[0].janelas;
        assert_eq!(j.len(), 1);
        assert_eq!((j[0].rotulo.as_str(), j[0].usado), ("30 dias", 52));
        assert_eq!(j[0].renova, Some(1_796_145_972));
    }

    fn servidor_falso(script: &str, limite: Duration) -> Result<String, String> {
        let filho = iniciar_comando(
            "/usr/bin/python3",
            &["-u", "-c", script],
            &std::env::temp_dir(),
            true,
        )
        .unwrap();
        consultar_cotas_codex(filho, limite)
    }

    #[test]
    fn test_codex_aguarda_handshake_e_resposta_sem_fechar_stdin() {
        let resposta = servidor_falso(r#"
import json, sys, time
assert json.loads(sys.stdin.readline())['method'] == 'initialize'
time.sleep(0.05)
print(json.dumps({'id': 1, 'result': {}}))
assert json.loads(sys.stdin.readline())['method'] == 'initialized'
assert json.loads(sys.stdin.readline())['method'] == 'account/rateLimits/read'
print(json.dumps({'method': 'account/updated', 'params': {}}))
time.sleep(0.05)
print(json.dumps({'id': 2, 'result': {'rateLimits': {'primary': {'usedPercent': 13, 'windowDurationMins': 300}}}}))
sys.stdin.read()
"#, Duration::from_secs(5)).unwrap();
        assert_eq!(ler_chatgpt(&resposta).grupos[0].janelas[0].usado, 13);
    }

    #[test]
    fn test_codex_preserva_erro_json_rpc() {
        let erro = servidor_falso(
            r#"
import json, sys
json.loads(sys.stdin.readline())
print(json.dumps({'id': 1, 'error': {'code': -1, 'message': 'login necessário'}}))
sys.stdin.read()
"#,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(erro.contains("login necessário"));
    }

    #[test]
    fn test_codex_sem_licenca_ou_sem_janelas_fica_inativo_no_card() {
        let erro = servidor_falso(
            r#"
import json, sys
assert json.loads(sys.stdin.readline())['method'] == 'initialize'
print(json.dumps({'id': 1, 'result': {}}))
assert json.loads(sys.stdin.readline())['method'] == 'initialized'
assert json.loads(sys.stdin.readline())['method'] == 'account/rateLimits/read'
print(json.dumps({'id': 2, 'error': {'code': -32603, 'message': '401 Unauthorized: token_expired'}}))
sys.stdin.read()
"#,
            Duration::from_secs(5),
        )
        .unwrap_err();
        let sem_licenca = provedor_com_erro(erro);
        assert!(!provedor_ativo(&sem_licenca));

        let sem_janelas = ler_chatgpt(
            r#"{"jsonrpc":"2.0","id":2,"result":{"rateLimits":{"primary":null,"secondary":null,"planType":"free"}}}"#,
        );
        assert!(sem_janelas.erro.is_some());
        assert!(!provedor_ativo(&sem_janelas));

        let agora = em(2026, 12, 2, 11, 20);
        let cotas = Cotas {
            claude: provedor_com_erro("sem percentuais no /usage".to_string()),
            antigravity: ler_antigravity(QUOTA),
            chatgpt: sem_licenca,
            lido_em: agora.timestamp(),
        };
        let card = renderizar_card(Some(&cotas), agora);
        assert!(!card.iter().any(|l| l.contains("ChatGPT / Codex")));
        assert!(card.iter().any(|l| l.contains("Antigravity")));
    }

    #[test]
    fn test_codex_tem_prazo_e_trata_saida_sem_resposta() {
        let inicio = Instant::now();
        assert!(
            servidor_falso("import time; time.sleep(10)", Duration::from_millis(100))
                .unwrap_err()
                .contains("a tempo")
        );
        assert!(inicio.elapsed() < Duration::from_secs(3));
        assert!(servidor_falso("pass", Duration::from_secs(5))
            .unwrap_err()
            .contains("sem responder"));
    }

    #[test]
    fn test_cache_ida_e_volta() {
        let pasta = std::env::temp_dir().join(format!("voz-cotas-{}", std::process::id()));
        let cotas = Cotas {
            claude: ler_claude(USAGE, em(2026, 10, 29, 4, 20)),
            antigravity: ler_antigravity(QUOTA),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: 1_790_000_000,
        };
        salvar_cache(&pasta, &cotas);
        assert_eq!(ler_cache(&pasta), Some(cotas));
        let _ = fs::remove_dir_all(&pasta);
    }

    #[test]
    fn test_cache_no_formato_antigo_e_ignorado() {
        let pasta = std::env::temp_dir().join(format!("voz-cotas-antigo-{}", std::process::id()));
        fs::create_dir_all(pasta.join("estado")).unwrap();
        fs::write(
            arquivo_cache(&pasta),
            r#"{"claude":{"modelos":[{"nome":"Opus 5.5","porcentagem":53}]}}"#,
        )
        .unwrap();
        assert_eq!(ler_cache(&pasta), None);
        // Cache da versão que guardava o percentual livre também é refeito.
        let grupo_livre = r#"{"erro":null,"grupos":[{"nome":"","janelas":[{"rotulo":"5h","livre":4,"renova":null}]}]}"#;
        fs::write(
            arquivo_cache(&pasta),
            format!(r#"{{"lido_em":1,"claude":{grupo_livre},"antigravity":{grupo_livre}}}"#),
        )
        .unwrap();
        assert_eq!(ler_cache(&pasta), None);
        // Cache antigo com fallback de histórico local também deve ser descartado.
        let grupo_ok = r#"{"erro":null,"grupos":[{"nome":"","janelas":[{"rotulo":"5h","usado":4,"renova":null}]}]}"#;
        let grupo_historico = r#"{"erro":null,"historico_em":1795655653,"grupos":[{"nome":"","janelas":[{"rotulo":"5h","usado":99,"renova":null}]}]}"#;
        fs::write(
            arquivo_cache(&pasta),
            format!(r#"{{"lido_em":1,"claude":{grupo_ok},"antigravity":{grupo_ok},"chatgpt":{grupo_historico}}}"#),
        )
        .unwrap();
        assert_eq!(ler_cache(&pasta), None);
        let _ = fs::remove_dir_all(&pasta);
    }

    #[test]
    fn test_cache_fresco_com_servico_inativo_e_invalido_sem_ativos() {
        let pasta = std::env::temp_dir().join(format!("voz-fresca-limpa-{}", std::process::id()));
        fs::create_dir_all(&pasta).unwrap();
        let agora = Local::now().timestamp();
        let com_inativo = Cotas {
            claude: provedor_com_erro("sem percentuais no /usage".to_string()),
            antigravity: ler_antigravity(QUOTA),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: agora,
        };
        assert!(fresca(&pasta, &com_inativo));

        let expirado = Cotas {
            lido_em: agora - VALIDADE_SEG - 1,
            ..com_inativo
        };
        assert!(!fresca(&pasta, &expirado));

        let todos_inativos = Cotas {
            claude: provedor_com_erro("indisponível".to_string()),
            antigravity: provedor_com_erro("agy não encontrado".to_string()),
            chatgpt: provedor_com_erro("codex não encontrado".to_string()),
            lido_em: agora,
        };
        assert!(!fresca(&pasta, &todos_inativos));
        let _ = fs::remove_dir_all(&pasta);
    }

    #[test]
    fn test_cache_sem_creditos_fica_invalido_quando_configurado() {
        let pasta = std::env::temp_dir().join(format!("voz-fresca-{}", std::process::id()));
        fs::create_dir_all(&pasta).unwrap();
        fs::write(
            pasta.join("config.json"),
            serde_json::json!({
                "creditos_gcp": {
                    "ativo": true,
                    "total": 400.0,
                    "usado_inicial": 10.0
                }
            })
            .to_string(),
        )
        .unwrap();

        let cotas_sem_creditos = Cotas {
            claude: ler_claude(USAGE, em(2026, 10, 29, 4, 20)),
            antigravity: ler_antigravity(QUOTA),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: Local::now().timestamp(),
        };

        assert!(!fresca(&pasta, &cotas_sem_creditos));

        let mut agy = ler_antigravity(QUOTA);
        let cfg = ConfigCreditosGcp {
            ativo: true,
            total: 400.0,
            usado_inicial: 10.0,
            moeda: "R$".to_string(),
            cotacao_usd: 5.8,
            data_inicio: 0,
        };
        agy.grupos.push(criar_grupo_creditos_gcp(&cfg, 0.0));
        let cotas_com_creditos = Cotas {
            claude: ler_claude(USAGE, em(2026, 10, 29, 4, 20)),
            antigravity: agy,
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: Local::now().timestamp(),
        };

        assert!(fresca(&pasta, &cotas_com_creditos));

        let _ = fs::remove_dir_all(&pasta);
    }

    #[test]
    fn test_formatar_renovacao() {
        let agora = em(2026, 10, 29, 4, 20);
        let hoje = em(2026, 10, 29, 6, 10).timestamp();
        let depois = em(2026, 11, 3, 19, 0).timestamp();
        let antes = em(2026, 10, 29, 4, 0).timestamp();
        assert_eq!(formatar_renovacao(hoje, agora), "06:10");
        assert_eq!(formatar_renovacao(depois, agora), "03/11 19:00");
        assert_eq!(formatar_renovacao(antes, agora), "já renovou");
    }

    #[test]
    fn test_card_tem_largura_constante() {
        let agora = em(2026, 10, 29, 4, 20);
        let tres_ativos = Cotas {
            claude: ler_claude(USAGE, agora),
            antigravity: ler_antigravity(QUOTA),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: agora.timestamp(),
        };
        let dois_ativos = Cotas {
            claude: provedor_com_erro("sem percentuais no /usage".to_string()),
            antigravity: ler_antigravity(QUOTA),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: agora.timestamp(),
        };
        let um_ativo = Cotas {
            claude: provedor_com_erro("indisponível".to_string()),
            antigravity: ler_antigravity(QUOTA),
            chatgpt: provedor_com_erro("codex não encontrado".to_string()),
            lido_em: agora.timestamp(),
        };
        let nenhum_ativo = Cotas {
            claude: provedor_com_erro("indisponível".to_string()),
            antigravity: provedor_com_erro("agy não encontrado".to_string()),
            chatgpt: Provedor {
                grupos: Vec::new(),
                erro: None,
            },
            lido_em: agora.timestamp(),
        };

        let casos = [
            (renderizar_card(Some(&tres_ativos), agora), 112),
            (renderizar_card(Some(&dois_ativos), agora), 75),
            (renderizar_card(Some(&um_ativo), agora), 38),
            (renderizar_card(Some(&nenhum_ativo), agora), 38),
            (renderizar_card(None, agora), 38),
        ];
        for (card, largura_esperada) in &casos {
            let larguras: HashSet<usize> = card.iter().map(|l| largura_visivel(l)).collect();
            assert_eq!(larguras, HashSet::from([*largura_esperada]), "{card:#?}");
        }

        let card_dois = &casos[1].0;
        assert!(!card_dois.iter().any(|l| l.contains("Claude Code")));
        assert!(!card_dois
            .iter()
            .any(|l| l.contains("sem percentuais no /usage")));
        assert!(card_dois.iter().any(|l| l.contains("Antigravity")));
        assert!(card_dois.iter().any(|l| l.contains("ChatGPT / Codex")));
        assert!(!card_dois.iter().any(|l| l.contains("lido às")));

        let card_um = &casos[2].0;
        assert!(card_um.iter().any(|l| l.contains("Antigravity")));
        assert!(card_um.iter().any(|l| l.contains("Argon Sem")));
        assert!(!card_um.iter().any(|l| l.contains("lido às")));

        let card_zero = &casos[3].0;
        assert!(card_zero
            .iter()
            .any(|l| l.contains("Nenhum serviço ativo no momento.")));
        assert!(!card_zero.iter().any(|l| l.contains("lido às")));
    }

    #[test]
    fn test_config_creditos_gcp_de_json() {
        assert_eq!(ConfigCreditosGcp::de_json(None), None);

        let desativado = serde_json::json!({"ativo": false});
        assert_eq!(ConfigCreditosGcp::de_json(Some(&desativado)), None);

        let cfg_json = serde_json::json!({
            "ativo": true,
            "total": 413.28,
            "usado_inicial": 14.69,
            "moeda": "R$",
            "cotacao_usd": 5.871,
            "data_inicio": "2026-11-02T11:45:00Z"
        });
        let cfg = ConfigCreditosGcp::de_json(Some(&cfg_json)).unwrap();
        assert!(cfg.ativo);
        assert_eq!(cfg.total, 413.28);
        assert_eq!(cfg.usado_inicial, 14.69);
        assert_eq!(cfg.moeda, "R$");
        assert_eq!(cfg.cotacao_usd, 5.871);
        assert!(cfg.data_inicio > 0);
    }

    #[test]
    fn test_criar_grupo_creditos_gcp_calcula_saldo_e_detalhe() {
        let cfg = ConfigCreditosGcp {
            ativo: true,
            total: 413.28,
            usado_inicial: 14.69,
            moeda: "R$".to_string(),
            cotacao_usd: 5.871,
            data_inicio: 1_790_000_000,
        };
        let grupo = criar_grupo_creditos_gcp(&cfg, 0.0);
        assert_eq!(grupo.nome, "Gemini 4 Argon (API GCP)");
        assert_eq!(grupo.janelas.len(), 1);
        let j = &grupo.janelas[0];
        assert_eq!(j.rotulo, "Créditos");
        assert_eq!(j.usado, 4);
        assert_eq!(j.renova, None);
        assert_eq!(j.detalhe.as_deref(), Some("R$ 398,59 livre"));
    }

    #[test]
    fn test_calcular_gasto_argon_incremental_com_transcripts() {
        let pasta = std::env::temp_dir().join(format!("voz-brain-test-{}", std::process::id()));
        let logs_dir = pasta
            .join("sessao-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).unwrap();

        let t1 = "2026-11-02T12:00:00Z";
        let t0 = "2026-11-01T12:00:00Z";

        let l1 = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "created_at": t1,
            "input_tokens": 100_000,
            "output_tokens": 10_000,
            "cache_read_tokens": 0
        })
        .to_string();

        let l0 = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "created_at": t0,
            "input_tokens": 500_000,
            "output_tokens": 50_000,
            "cache_read_tokens": 0
        })
        .to_string();

        fs::write(logs_dir.join("transcript.jsonl"), format!("{l0}\n{l1}\n")).unwrap();

        let dt_inicio = DateTime::parse_from_rfc3339("2026-11-02T11:45:00Z")
            .unwrap()
            .timestamp();

        let gasto = calcular_gasto_argon_incremental(&pasta, dt_inicio, 5.0);
        assert!((gasto - 0.875).abs() < 0.001);

        let _ = fs::remove_dir_all(&pasta);
    }

    #[test]
    fn test_card_com_creditos_gcp_tem_largura_constante() {
        let agora = em(2026, 11, 2, 12, 0);
        let cfg = ConfigCreditosGcp {
            ativo: true,
            total: 413.28,
            usado_inicial: 14.69,
            moeda: "R$".to_string(),
            cotacao_usd: 5.871,
            data_inicio: 1_790_000_000,
        };
        let mut agy = ler_antigravity(QUOTA);
        agy.grupos.insert(0, criar_grupo_creditos_gcp(&cfg, 0.0));

        let cotas = Cotas {
            claude: ler_claude(USAGE, agora),
            antigravity: agy,
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: agora.timestamp(),
        };

        let card = renderizar_card(Some(&cotas), agora);
        let larguras: HashSet<usize> = card.iter().map(|l| largura_visivel(l)).collect();
        assert_eq!(
            larguras.len(),
            1,
            "largura inconsistente com créditos: {card:#?}"
        );
        assert!(card.iter().any(|l| l.contains("Flash 5h")));
        assert!(card.iter().any(|l| l.contains("Flash Sem")));
        assert!(card.iter().any(|l| l.contains("Argon Sem")));
        assert!(card.iter().any(|l| l.contains("Argon API")));
    }

    const QUOTA_HYDROGEN: &str = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
        {"name":"Claude and GPT models","description":"Models within this group: Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B","buckets":[
            {"window":"weekly","remaining_fraction":0,"reset_time":"2026-11-16T12:00:00Z"},
            {"window":"5h","remaining_fraction":1,"reset_time":"2026-11-15T17:00:00Z"}]},
        {"name":"Gemini Models","description":"Models within this group: Gemini 4 Hydrogen, Gemini 3.8 Flash","buckets":[
            {"window":"weekly","remaining_fraction":0.98,"reset_time":"2026-11-21T15:00:00Z"},
            {"window":"5h","remaining_fraction":0.96,"reset_time":"2026-11-15T16:34:00Z"}]},
        {"name":"Gemini 4 Argon","description":"For paid Pro plans, Argon quota is separate.","buckets":[
            {"window":"weekly","remaining_fraction":1,"reset_time":"2026-11-22T12:00:00Z"}]}]}}}"#;

    #[test]
    fn test_ler_antigravity_ordena_hydrogen() {
        let p = ler_antigravity(QUOTA_HYDROGEN);
        assert_eq!(p.erro, None);
        let nomes: Vec<&str> = p.grupos.iter().map(|g| g.nome.as_str()).collect();
        assert_eq!(
            nomes,
            [
                "Gemini 4 Argon",
                "Gemini 4 Hydrogen, Gemini 3.8 Flash",
                "Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B",
            ]
        );
        let hf = &p.grupos[1].janelas;
        assert_eq!((hf[0].rotulo.as_str(), hf[0].usado), ("5h", 4));
        assert_eq!((hf[1].rotulo.as_str(), hf[1].usado), ("Semana", 2));
    }

    #[test]
    fn test_card_exibe_hydrogen_compartilhado_e_largura_constante() {
        let agora = em(2026, 11, 15, 11, 40);
        let cotas = Cotas {
            claude: ler_claude(USAGE, agora),
            antigravity: ler_antigravity(QUOTA_HYDROGEN),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: agora.timestamp(),
        };

        let card = renderizar_card(Some(&cotas), agora);
        let larguras: HashSet<usize> = card.iter().map(|l| largura_visivel(l)).collect();
        assert_eq!(
            larguras.len(),
            1,
            "largura inconsistente com Hydrogen: {card:#?}"
        );
        assert!(card.iter().any(|l| l.contains("Argon Sem")));
        assert!(card.iter().any(|l| l.contains("Hyd/Fl 5h")));
        assert!(card.iter().any(|l| l.contains("Hyd/Fl Sem")));
        assert!(card.iter().any(|l| l.contains("Claude/GPT")));
        assert!(!card.iter().any(|l| l.contains("Flash 5h")));
        assert!(!card.iter().any(|l| l.contains('…')));
    }

    #[test]
    fn test_card_exibe_hydrogen_isolado_sem_truncar() {
        let agora = em(2026, 11, 15, 11, 40);
        let quota_isolado = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
            {"name":"Gemini 4 Argon","description":"For paid Pro plans, Argon quota is separate.","buckets":[
                {"window":"weekly","remaining_fraction":1,"reset_time":"2026-11-22T12:00:00Z"}]},
            {"name":"Gemini 4 Hydrogen","description":"Models within this group: Gemini 4 Hydrogen","buckets":[
                {"window":"5h","remaining_fraction":0.75,"reset_time":"2026-11-15T16:34:00Z"},
                {"window":"weekly","remaining_fraction":0.90,"reset_time":"2026-11-21T15:00:00Z"}]},
            {"name":"Gemini Flash","description":"Models within this group: Gemini 3.8 Flash","buckets":[
                {"window":"5h","remaining_fraction":0.95,"reset_time":"2026-11-15T16:34:00Z"},
                {"window":"weekly","remaining_fraction":0.98,"reset_time":"2026-11-21T15:00:00Z"}]}]}}}"#;
        let cotas = Cotas {
            claude: ler_claude(USAGE, agora),
            antigravity: ler_antigravity(quota_isolado),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: agora.timestamp(),
        };

        let card = renderizar_card(Some(&cotas), agora);
        let larguras: HashSet<usize> = card.iter().map(|l| largura_visivel(l)).collect();
        assert_eq!(
            larguras.len(),
            1,
            "largura inconsistente com Hydrogen isolado: {card:#?}"
        );
        assert!(card.iter().any(|l| l.contains("Hydro 5h")));
        assert!(card.iter().any(|l| l.contains("Hydro Sem")));
        assert!(card.iter().any(|l| l.contains("Flash 5h")));
        assert!(card.iter().any(|l| l.contains("Flash Sem")));
        assert!(!card.iter().any(|l| l.contains("Gemini 4 H")));
        assert!(!card.iter().any(|l| l.contains('…')));
    }

    const QUOTA_NEON: &str = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
        {"name":"Claude and GPT models","description":"Models within this group: Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B","buckets":[
            {"window":"weekly","remaining_fraction":1,"reset_time":"2026-11-25T22:01:08Z"},
            {"window":"5h","remaining_fraction":1,"reset_time":"2026-11-19T03:01:08Z"}]},
        {"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon, Gemini 4 Hydrogen, Orchestrator (Neon), Gemini 3.8 Flash","buckets":[
            {"window":"weekly","remaining_fraction":0.97,"reset_time":"2026-11-25T21:53:22Z"},
            {"window":"5h","remaining_fraction":0.92,"reset_time":"2026-11-19T02:53:22Z"}]},
        {"name":"Gemini 4 Argon","description":"For paid Pro plans, Argon quota is separate.","buckets":[
            {"window":"weekly","remaining_fraction":1,"reset_time":"2026-11-25T22:01:08Z"}]}]}}}"#;

    #[test]
    fn test_ler_antigravity_ordena_neon() {
        let p = ler_antigravity(QUOTA_NEON);
        assert_eq!(p.erro, None);
        let nomes: Vec<&str> = p.grupos.iter().map(|g| g.nome.as_str()).collect();
        assert_eq!(
            nomes,
            [
                "Gemini 4 Argon",
                "Gemini 4 Neon, Gemini 4 Hydrogen, Orchestrator (Neon), Gemini 3.8 Flash",
                "Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B",
            ]
        );
        let nhf = &p.grupos[1].janelas;
        assert_eq!((nhf[0].rotulo.as_str(), nhf[0].usado), ("5h", 8));
        assert_eq!((nhf[1].rotulo.as_str(), nhf[1].usado), ("Semana", 3));
    }

    #[test]
    fn test_card_exibe_neon_compartilhado_e_largura_constante() {
        let agora = em(2026, 11, 18, 19, 0);
        let cotas = Cotas {
            claude: ler_claude(USAGE, agora),
            antigravity: ler_antigravity(QUOTA_NEON),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: agora.timestamp(),
        };

        let card = renderizar_card(Some(&cotas), agora);
        let larguras: HashSet<usize> = card.iter().map(|l| largura_visivel(l)).collect();
        assert_eq!(
            larguras.len(),
            1,
            "largura inconsistente com Neon: {card:#?}"
        );
        assert!(card.iter().any(|l| l.contains("Argon Sem")));
        assert!(card.iter().any(|l| l.contains("N/H/F 5h")));
        assert!(card.iter().any(|l| l.contains("N/H/F Sem")));
        assert!(card.iter().any(|l| l.contains("Claude/GPT")));
        assert!(!card.iter().any(|l| l.contains("Hyd/Fl")));
        assert!(!card.iter().any(|l| l.contains("Flash 5h")));
        assert!(!card.iter().any(|l| l.contains('…')));
    }

    #[test]
    fn test_card_exibe_neon_isolado_sem_truncar() {
        let agora = em(2026, 11, 18, 19, 0);
        let quota_isolado = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
            {"name":"Gemini Flash","description":"Models within this group: Gemini 3.8 Flash","buckets":[
                {"window":"5h","remaining_fraction":0.95,"reset_time":"2026-11-19T02:53:22Z"},
                {"window":"weekly","remaining_fraction":0.98,"reset_time":"2026-11-25T21:53:22Z"}]},
            {"name":"Gemini 4 Neon","description":"Models within this group: Gemini 4 Neon, Orchestrator (Neon)","buckets":[
                {"window":"5h","remaining_fraction":0.80,"reset_time":"2026-11-19T02:53:22Z"},
                {"window":"weekly","remaining_fraction":0.90,"reset_time":"2026-11-25T21:53:22Z"}]},
            {"name":"Gemini 4 Argon","description":"For paid Pro plans, Argon quota is separate.","buckets":[
                {"window":"weekly","remaining_fraction":1,"reset_time":"2026-11-25T22:01:08Z"}]},
            {"name":"Gemini 4 Hydrogen","description":"Models within this group: Gemini 4 Hydrogen","buckets":[
                {"window":"5h","remaining_fraction":0.75,"reset_time":"2026-11-19T02:53:22Z"},
                {"window":"weekly","remaining_fraction":0.88,"reset_time":"2026-11-25T21:53:22Z"}]}]}}}"#;
        let cotas = Cotas {
            claude: ler_claude(USAGE, agora),
            antigravity: ler_antigravity(quota_isolado),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: agora.timestamp(),
        };

        let card = renderizar_card(Some(&cotas), agora);
        let larguras: HashSet<usize> = card.iter().map(|l| largura_visivel(l)).collect();
        assert_eq!(
            larguras.len(),
            1,
            "largura inconsistente com Neon isolado: {card:#?}"
        );
        let pos_argon = card.iter().position(|l| l.contains("Argon Sem")).unwrap();
        let pos_neon = card.iter().position(|l| l.contains("Neon 5h")).unwrap();
        let pos_hydro = card.iter().position(|l| l.contains("Hydro 5h")).unwrap();
        let pos_flash = card.iter().position(|l| l.contains("Flash 5h")).unwrap();
        assert!(pos_argon < pos_neon && pos_neon < pos_hydro && pos_hydro < pos_flash);
        assert!(card.iter().any(|l| l.contains("Neon Sem")));
        assert!(card.iter().any(|l| l.contains("Hydro Sem")));
        assert!(card.iter().any(|l| l.contains("Flash Sem")));
        assert!(!card.iter().any(|l| l.contains("Gemini 4 N")));
        assert!(!card.iter().any(|l| l.contains('…')));
    }

    #[test]
    fn test_rotulo_grupo_gemini_pares_com_neon() {
        assert_eq!(
            rotulo_grupo_gemini("Gemini 4 Neon, Gemini 4 Hydrogen"),
            Some(("Neo/Hy", "Neo/Hyd"))
        );
        assert_eq!(
            rotulo_grupo_gemini("Gemini 4 Neon, Gemini 3.8 Flash"),
            Some(("Neo/Fl", "Neo/Fl"))
        );
        assert_eq!(
            rotulo_grupo_gemini("Gemini 4 Neon, Gemini 4 Hydrogen, Gemini 3.8 Flash"),
            Some(("N/H/F", "N/H/F"))
        );
    }

    const QUOTA_GEMINI_UNIFICADO: &str = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
        {"name":"Claude and GPT models","description":"Models within this group: Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B","buckets":[
            {"window":"weekly","remaining_fraction":0.4795,"reset_time":"2026-11-26T15:15:09Z"},
            {"window":"5h","remaining_fraction":1,"reset_time":"2026-11-24T01:51:22Z"}]},
        {"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon, Gemini 4 Argon, Gemini 4 Hydrogen, Orchestrator (Neon), Orchestrator (Argon), Gemini 3.8 Flash","buckets":[
            {"window":"weekly","remaining_fraction":0.9667,"reset_time":"2026-11-30T20:08:42Z"},
            {"window":"5h","remaining_fraction":0.9166,"reset_time":"2026-11-24T01:08:42Z"}]}]}}}"#;

    #[test]
    fn test_ler_antigravity_ordena_gemini_unificado_com_argon() {
        let p = ler_antigravity(QUOTA_GEMINI_UNIFICADO);
        assert_eq!(p.erro, None);
        let nomes: Vec<&str> = p.grupos.iter().map(|g| g.nome.as_str()).collect();
        assert_eq!(
            nomes,
            [
                "Gemini 4 Neon, Gemini 4 Argon, Gemini 4 Hydrogen, Orchestrator (Neon), Orchestrator (Argon), Gemini 3.8 Flash",
                "Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B",
            ]
        );
        let gemini = &p.grupos[0].janelas;
        assert_eq!((gemini[0].rotulo.as_str(), gemini[0].usado), ("5h", 8));
        assert_eq!((gemini[1].rotulo.as_str(), gemini[1].usado), ("Semana", 3));
    }

    #[test]
    fn test_card_exibe_gemini_unificado_com_argon_sem_mascarar_janelas() {
        let agora = em(2026, 11, 23, 17, 50);
        let cotas = Cotas {
            claude: provedor_com_erro("sem percentuais no /usage".to_string()),
            antigravity: ler_antigravity(QUOTA_GEMINI_UNIFICADO),
            chatgpt: ler_chatgpt(CHATGPT),
            lido_em: agora.timestamp(),
        };

        let card = renderizar_card(Some(&cotas), agora);
        let larguras: HashSet<usize> = card.iter().map(|l| largura_visivel(l)).collect();
        assert_eq!(
            larguras.len(),
            1,
            "largura inconsistente com Gemini unificado: {card:#?}"
        );
        let linha_5h = card
            .iter()
            .find(|l| l.contains("Gemini 5h"))
            .expect("deve exibir Gemini 5h");
        let linha_sem = card
            .iter()
            .find(|l| l.contains("Gemini Sem"))
            .expect("deve exibir Gemini Sem");
        assert!(linha_5h.contains("8%"), "esperado 8% em 5h: {linha_5h}");
        assert!(linha_sem.contains("3%"), "esperado 3% em Sem: {linha_sem}");
        assert!(card.iter().any(|l| l.contains("Claude/GPT")));
        assert!(!card.iter().any(|l| l.contains("Argon Sem")));
        assert!(!card.iter().any(|l| l.contains('…')));
    }

    #[test]
    fn test_argon_isolado_com_duas_janelas_exibe_5h_e_sem() {
        let agora = em(2026, 11, 23, 17, 50);
        let quota_argon_duplo = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
            {"name":"Gemini 4 Argon","description":"For paid Pro plans, Argon quota is separate.","buckets":[
                {"window":"5h","remaining_fraction":0.85,"reset_time":"2026-11-24T01:08:42Z"},
                {"window":"weekly","remaining_fraction":0.60,"reset_time":"2026-11-30T20:08:42Z"}]}]}}}"#;
        let cotas = Cotas {
            claude: provedor_com_erro("inativo".to_string()),
            antigravity: ler_antigravity(quota_argon_duplo),
            chatgpt: provedor_com_erro("inativo".to_string()),
            lido_em: agora.timestamp(),
        };

        let card = renderizar_card(Some(&cotas), agora);
        let larguras: HashSet<usize> = card.iter().map(|l| largura_visivel(l)).collect();
        assert_eq!(larguras.len(), 1, "{card:#?}");
        let linha_5h = card
            .iter()
            .find(|l| l.contains("Argon 5h"))
            .expect("deve exibir Argon 5h");
        let linha_sem = card
            .iter()
            .find(|l| l.contains("Argon Sem"))
            .expect("deve exibir Argon Sem");
        assert!(linha_5h.contains("15%"), "{linha_5h}");
        assert!(linha_sem.contains("40%"), "{linha_sem}");
        assert!(!card.iter().any(|l| l.contains('…')));
    }

    #[test]
    fn test_card_com_gemini_api_sem_teto_e_com_teto_largura_constante() {
        let agora = em(2026, 12, 18, 9, 50);
        let resumo = crate::gemini_api::ResumoUsoApi {
            requisicoes: 64,
            tokens_entrada: 250_000,
            tokens_saida: 35_000,
            tokens_cache: 4_750_000,
            custo_usd: 1.91,
        };

        let mut agy_sem_teto = ler_antigravity(QUOTA_NEON);
        let cfg_livre = crate::gemini_api::ConfigApiGemini::de_json(None);
        agy_sem_teto
            .grupos
            .push(crate::gemini_api::criar_grupo_api_gemini(
                &cfg_livre, &resumo, 0.0, false,
            ));

        let cotas_sem_teto = Cotas {
            claude: ler_claude(USAGE, agora),
            antigravity: agy_sem_teto,
            chatgpt: provedor_com_erro("inativo".to_string()),
            lido_em: agora.timestamp(),
        };
        let card_livre = renderizar_card(Some(&cotas_sem_teto), agora);
        let larguras: HashSet<usize> = card_livre.iter().map(|l| largura_visivel(l)).collect();
        assert_eq!(larguras, HashSet::from([75]), "{card_livre:#?}");
        let linha_api = card_livre
            .iter()
            .find(|l| l.contains("│ API "))
            .expect("deve exibir API");
        assert!(linha_api.contains("~$ 1,91"), "{linha_api}");
        assert!(linha_api.contains("64 req (mês)"), "{linha_api}");
        assert!(!linha_api.contains("Gemini API"));
        assert!(!linha_api.contains('%'));
        assert!(!card_livre.iter().any(|l| l.contains('…')));

        let mut agy_com_teto = ler_antigravity(QUOTA_NEON);
        let cfg_teto_json = serde_json::json!({
            "ativo": true,
            "limite": 90.0,
            "usado_inicial": 19.24,
            "moeda": "R$",
            "cotacao_usd": 5.935
        });
        let cfg_teto = crate::gemini_api::ConfigApiGemini::de_json(Some(&cfg_teto_json));
        agy_com_teto
            .grupos
            .push(crate::gemini_api::criar_grupo_api_gemini(
                &cfg_teto,
                &crate::gemini_api::ResumoUsoApi::default(),
                cfg_teto.usado_inicial,
                true,
            ));
        let cotas_com_teto = Cotas {
            claude: ler_claude(USAGE, agora),
            antigravity: agy_com_teto,
            chatgpt: provedor_com_erro("inativo".to_string()),
            lido_em: agora.timestamp(),
        };
        let card_teto = renderizar_card(Some(&cotas_com_teto), agora);
        let larguras_teto: HashSet<usize> = card_teto.iter().map(|l| largura_visivel(l)).collect();
        assert_eq!(larguras_teto, HashSet::from([75]), "{card_teto:#?}");
        let linha_teto = card_teto
            .iter()
            .find(|l| l.contains("│ API "))
            .expect("deve exibir API com barra");
        assert!(linha_teto.contains("21%"), "{linha_teto}");
        assert!(linha_teto.contains("R$19,24"), "{linha_teto}");
        assert!(!linha_teto.contains("Gemini API"));
    }

    #[test]
    fn test_fresca_invalida_quando_api_gemini_ativada_ou_desativada() {
        let pasta = std::env::temp_dir().join(format!("voz-fresca-api-{}", std::process::id()));
        fs::create_dir_all(&pasta).unwrap();
        fs::write(
            pasta.join("config.json"),
            serde_json::json!({
                "api_gemini": {
                    "ativo": true,
                    "limite_usd": 20.0
                }
            })
            .to_string(),
        )
        .unwrap();

        let agora = Local::now().timestamp();
        let sem_api = Cotas {
            claude: ler_claude(USAGE, em(2026, 12, 18, 9, 50)),
            antigravity: ler_antigravity(QUOTA),
            chatgpt: provedor_com_erro("inativo".to_string()),
            lido_em: agora,
        };
        assert!(!fresca(&pasta, &sem_api));

        let mut agy_com_api = ler_antigravity(QUOTA);
        let cfg = crate::gemini_api::ConfigApiGemini::de_json(None);
        agy_com_api
            .grupos
            .push(crate::gemini_api::criar_grupo_api_gemini(
                &cfg,
                &crate::gemini_api::ResumoUsoApi::default(),
                0.0,
                false,
            ));
        let com_api = Cotas {
            antigravity: agy_com_api,
            ..sem_api
        };
        assert!(fresca(&pasta, &com_api));

        fs::write(
            pasta.join("config.json"),
            serde_json::json!({"api_gemini": {"ativo": false}}).to_string(),
        )
        .unwrap();
        assert!(!fresca(&pasta, &com_api));

        let _ = fs::remove_dir_all(&pasta);
    }
}
