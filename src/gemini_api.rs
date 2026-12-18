//! Rastreamento local do uso da Gemini API (`agy -api`) para o painel.
//!
//! A Gemini Developer API e o Google AI Studio não oferecem endpoint público
//! para consultar saldo, teto configurado (*spend cap*) ou cota gratuita pela
//! chave de acesso. Para evitar misturar o consumo da chave com o da assinatura
//! OAuth do Antigravity, cruzamos os logs (`authMethod=gemini_api_key`) com os
//! turnos em `transcript.jsonl`, persistindo as janelas descobertas em disco.

use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone};
use regex::Regex;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cotas::{Grupo, Janela};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierApi {
    Payg,
    Gratuito,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigApiGemini {
    pub ativo: Option<bool>,
    pub tier: TierApi,
    pub limite: Option<f64>,
    pub limite_rpd: Option<u64>,
    pub usado_inicial: f64,
    pub moeda: String,
    pub cotacao_usd: f64,
    pub data_inicio: Option<i64>,
}

impl ConfigApiGemini {
    pub fn de_json(bloco: Option<&serde_json::Value>) -> Self {
        let Some(b) = bloco else {
            return Self::padrao();
        };

        let ativo = b.get("ativo").and_then(|a| a.as_bool());
        let tier = match b.get("tier").and_then(|t| t.as_str()) {
            Some(t) if t.eq_ignore_ascii_case("free") || t.eq_ignore_ascii_case("gratuito") => {
                TierApi::Gratuito
            }
            _ => {
                if b.get("gratuita").and_then(|g| g.as_bool()) == Some(true) {
                    TierApi::Gratuito
                } else {
                    TierApi::Payg
                }
            }
        };

        let limite_usd = b.get("limite_usd").and_then(|v| v.as_f64());
        let limite_geral = b
            .get("limite")
            .or_else(|| b.get("total"))
            .and_then(|v| v.as_f64());

        let moeda = b
            .get("moeda")
            .and_then(|m| m.as_str())
            .map(String::from)
            .unwrap_or_else(|| {
                if b.get("cotacao_usd").is_some() && limite_usd.is_none() {
                    "R$".to_string()
                } else {
                    "$".to_string()
                }
            });

        let cotacao_usd = b.get("cotacao_usd").and_then(|v| v.as_f64()).unwrap_or({
            if moeda == "R$" {
                5.871
            } else {
                1.0
            }
        });

        let limite = limite_geral.or_else(|| limite_usd.map(|u| u * cotacao_usd));
        let limite_rpd = b.get("limite_rpd").and_then(|v| v.as_u64());
        let usado_inicial = b
            .get("usado_inicial")
            .and_then(|v| v.as_f64())
            .or_else(|| {
                b.get("usado_inicial_usd")
                    .and_then(|v| v.as_f64())
                    .map(|u| u * cotacao_usd)
            })
            .unwrap_or(0.0);

        let data_inicio = b
            .get("data_inicio")
            .and_then(|d| d.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp());

        Self {
            ativo,
            tier,
            limite,
            limite_rpd,
            usado_inicial,
            moeda,
            cotacao_usd,
            data_inicio,
        }
    }

    fn padrao() -> Self {
        Self {
            ativo: None,
            tier: TierApi::Payg,
            limite: None,
            limite_rpd: None,
            usado_inicial: 0.0,
            moeda: "$".to_string(),
            cotacao_usd: 1.0,
            data_inicio: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EstadoUsoApi {
    pub ultimo_scan_logs: i64,
    pub logs_abertos: Vec<String>,
    pub janelas: BTreeMap<String, Vec<[i64; 2]>>,
    pub janelas_abertas: BTreeMap<String, [i64; 2]>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResumoUsoApi {
    pub requisicoes: u64,
    pub tokens_entrada: u64,
    pub tokens_saida: u64,
    pub tokens_cache: u64,
    pub custo_usd: f64,
}

/// Verifica apenas a presença da chave do Gemini no ambiente ou cofre local,
/// sem ler nem expor o valor do segredo.
pub fn chave_gemini_configurada() -> bool {
    if std::env::var("GEMINI_API_KEY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }

    if cfg!(target_os = "macos")
        && Command::new("security")
            .args(["find-generic-password", "-s", "gemini-api-key"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    {
        return true;
    }

    if let Some(cred_path) = caminho_credenciais() {
        if let Ok(texto) = fs::read_to_string(cred_path) {
            if texto.lines().any(|l| {
                let l = l.trim();
                !l.starts_with('#')
                    && l.split_once('=')
                        .map(|(k, v)| k.trim() == "gemini-api-key" && !v.trim().is_empty())
                        .unwrap_or(false)
            }) {
                return true;
            }
        }
    }

    false
}

fn caminho_credenciais() -> Option<PathBuf> {
    if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("voz").join("credentials"))
            .filter(|p| p.is_file())
            .or_else(|| {
                crate::platform::pasta_usuario()
                    .map(|p| p.join(".config").join("voz").join("credentials"))
            })
    } else {
        crate::platform::pasta_usuario().map(|p| p.join(".config").join("voz").join("credentials"))
    }
}

fn arquivo_estado(base: &Path) -> PathBuf {
    base.join("estado").join("uso-gemini-api.json")
}

pub fn carregar_estado(base: &Path) -> EstadoUsoApi {
    let Ok(texto) = fs::read_to_string(arquivo_estado(base)) else {
        return EstadoUsoApi::default();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&texto) else {
        return EstadoUsoApi::default();
    };
    let ultimo_scan_logs = v
        .get("ultimo_scan_logs")
        .and_then(|u| u.as_i64())
        .unwrap_or(0);
    let logs_abertos = v
        .get("logs_abertos")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut janelas = BTreeMap::new();
    if let Some(obj) = v.get("janelas").and_then(|j| j.as_object()) {
        for (cid, lista) in obj {
            let Some(arr) = lista.as_array() else {
                continue;
            };
            let mut pares = Vec::new();
            for item in arr {
                let Some(par) = item.as_array() else {
                    continue;
                };
                if let (Some(a), Some(b)) = (
                    par.first().and_then(|x| x.as_i64()),
                    par.get(1).and_then(|x| x.as_i64()),
                ) {
                    if a <= b {
                        pares.push([a, b]);
                    }
                }
            }
            if !pares.is_empty() {
                mesclar_intervalos(&mut pares);
                janelas.insert(cid.clone(), pares);
            }
        }
    }
    EstadoUsoApi {
        ultimo_scan_logs,
        logs_abertos,
        janelas,
        janelas_abertas: BTreeMap::new(),
    }
}

pub fn salvar_estado(base: &Path, estado: &EstadoUsoApi) {
    let janelas_json: serde_json::Map<String, serde_json::Value> = estado
        .janelas
        .iter()
        .map(|(cid, pares)| {
            let arr = pares
                .iter()
                .map(|[a, b]| serde_json::json!([a, b]))
                .collect::<Vec<_>>();
            (cid.clone(), serde_json::Value::Array(arr))
        })
        .collect();
    let valor = serde_json::json!({
        "ultimo_scan_logs": estado.ultimo_scan_logs,
        "logs_abertos": estado.logs_abertos,
        "janelas": janelas_json,
    });
    if let Ok(texto) = serde_json::to_string_pretty(&valor) {
        let _ = fs::create_dir_all(base.join("estado"));
        let _ = fs::write(arquivo_estado(base), texto);
    }
}

fn mesclar_intervalos(intervalos: &mut Vec<[i64; 2]>) {
    if intervalos.len() <= 1 {
        return;
    }
    intervalos.sort_unstable_by_key(|p| (p[0], p[1]));
    let mut mesclados: Vec<[i64; 2]> = Vec::with_capacity(intervalos.len());
    for par in intervalos.iter().copied() {
        if let Some(ultimo) = mesclados.last_mut() {
            if par[0] <= ultimo[1] {
                ultimo[1] = ultimo[1].max(par[1]);
                continue;
            }
        }
        mesclados.push(par);
    }
    *intervalos = mesclados;
}

fn adicionar_janela(janelas: &mut BTreeMap<String, Vec<[i64; 2]>>, cid: &str, a: i64, b: i64) {
    if a > b {
        return;
    }
    let lista = janelas.entry(cid.to_string()).or_default();
    lista.push([a, b]);
    mesclar_intervalos(lista);
}

fn ano_e_mes_arquivo_log(nome: &str) -> Option<(i32, u32)> {
    let resto = nome.strip_prefix("cli-")?;
    if resto.len() < 8 {
        return None;
    }
    let ano: i32 = resto[0..4].parse().ok()?;
    let mes: u32 = resto[4..6].parse().ok()?;
    Some((ano, mes))
}

fn parse_ts_linha_log(linha: &str, ano_arq: i32, mes_arq: u32) -> Option<i64> {
    let b = linha.as_bytes();
    if b.len() < 14 || !matches!(b[0], b'I' | b'W' | b'E' | b'F') {
        return None;
    }
    let mm: u32 = linha.get(1..3)?.parse().ok()?;
    let dd: u32 = linha.get(3..5)?.parse().ok()?;
    let hh: u32 = linha.get(6..8)?.parse().ok()?;
    let mi: u32 = linha.get(9..11)?.parse().ok()?;
    let ss: u32 = linha.get(12..14)?.parse().ok()?;
    let ano = if mes_arq == 12 && mm == 1 {
        ano_arq + 1
    } else {
        ano_arq
    };
    let data = NaiveDate::from_ymd_opt(ano, mm, dd)?;
    let ndt: NaiveDateTime = data.and_hms_opt(hh, mi, ss)?;
    Local
        .from_local_datetime(&ndt)
        .earliest()
        .map(|dt| dt.timestamp())
}

/// Atualiza `estado` com janelas autenticadas via `authMethod=gemini_api_key`
/// presentes nos logs do `agy` modificados desde a última varredura.
pub fn atualizar_estado_com_logs(
    pasta_logs: &Path,
    pasta_brain: &Path,
    estado: &mut EstadoUsoApi,
) -> bool {
    let Ok(entries) = fs::read_dir(pasta_logs) else {
        return false;
    };

    let agora_ts = Local::now().timestamp();
    let corte_scan = estado
        .ultimo_scan_logs
        .saturating_sub(5)
        .min(agora_ts.saturating_sub(7_200));
    let mut maior_mtime = estado.ultimo_scan_logs;
    let mut alterou = false;
    estado.janelas_abertas.clear();

    let abertos_anteriores: std::collections::HashSet<String> =
        estado.logs_abertos.iter().cloned().collect();
    let mut novos_abertos: Vec<String> = Vec::new();

    let re_conv = Regex::new(
        r"(?:Starting conversation update stream for|Created conversation|Resuming conversation|Forwarding user message to conversation|Sending user message to conversation|Print mode: conversation=) ([0-9a-f-]{36})",
    )
    .expect("regex de conversa no log");

    let mut arquivos: Vec<(PathBuf, String, i64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(nome) = path.file_name().and_then(|n| n.to_str()).map(String::from) else {
            continue;
        };
        if !nome.starts_with("cli-") || !nome.ends_with(".log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if mtime > maior_mtime {
            maior_mtime = mtime;
        }
        if estado.ultimo_scan_logs > 0 && mtime < corte_scan && !abertos_anteriores.contains(&nome)
        {
            continue;
        }
        arquivos.push((path, nome, mtime));
    }
    arquivos.sort_by(|a, b| a.1.cmp(&b.1));

    let mut novas_conversas: Vec<String> = Vec::new();

    for (path, nome, mtime) in arquivos {
        let Some((ano_arq, mes_arq)) = ano_e_mes_arquivo_log(&nome) else {
            continue;
        };
        let Ok(arquivo) = fs::File::open(&path) else {
            continue;
        };
        let mut leitor = BufReader::new(arquivo);

        let mut eh_api_key = false;
        let mut linha = String::new();
        let mut linhas_restantes = Vec::new();
        let mut num_linhas = 0usize;

        loop {
            linha.clear();
            let Ok(lidos) = leitor.read_line(&mut linha) else {
                break;
            };
            if lidos == 0 {
                break;
            }
            num_linhas += 1;

            if !eh_api_key {
                if linha.contains("authMethod=gemini_api_key") {
                    eh_api_key = true;
                } else if linha.contains("authMethod=") || num_linhas >= 400 {
                    break;
                }
            }

            if eh_api_key {
                linhas_restantes.push(linha.clone());
            }
        }

        if !eh_api_key {
            continue;
        }

        let mut cur_cid: Option<String> = None;
        let mut cur_start: Option<i64> = None;
        let mut last_ts: Option<i64> = None;
        let mut saiu = false;

        for l in &linhas_restantes {
            let Some(ts) = parse_ts_linha_log(l, ano_arq, mes_arq) else {
                continue;
            };
            last_ts = Some(ts);

            if let Some(cap) = re_conv.captures(l) {
                let cid = &cap[1];
                if cur_cid.as_deref() != Some(cid) {
                    if let (Some(ant_cid), Some(ant_ini)) = (cur_cid.take(), cur_start.take()) {
                        adicionar_janela(&mut estado.janelas, &ant_cid, ant_ini - 2, ts + 2);
                        novas_conversas.push(ant_cid);
                        alterou = true;
                    }
                    cur_cid = Some(cid.to_string());
                    cur_start = Some(ts);
                }
            } else if l.contains("CLI program exited") {
                saiu = true;
                if let (Some(ant_cid), Some(ant_ini)) = (cur_cid.take(), cur_start.take()) {
                    adicionar_janela(&mut estado.janelas, &ant_cid, ant_ini - 2, ts + 2);
                    novas_conversas.push(ant_cid);
                    alterou = true;
                }
            } else if l.contains("Stopping conversation stream") {
                if let (Some(ant_cid), Some(ant_ini)) = (cur_cid.take(), cur_start.take()) {
                    adicionar_janela(&mut estado.janelas, &ant_cid, ant_ini - 2, ts + 2);
                    novas_conversas.push(ant_cid);
                    alterou = true;
                }
            }
        }

        if !saiu && agora_ts.saturating_sub(mtime) <= 14_400 {
            novos_abertos.push(nome);
        }

        if let (Some(ant_cid), Some(ant_ini), Some(ultimo_ts)) = (cur_cid, cur_start, last_ts) {
            let fim_persistido = ultimo_ts.max(mtime) + 15;
            adicionar_janela(&mut estado.janelas, &ant_cid, ant_ini - 2, fim_persistido);
            if !saiu && agora_ts.saturating_sub(mtime) <= 900 {
                estado
                    .janelas_abertas
                    .entry(ant_cid.clone())
                    .and_modify(|p| {
                        p[0] = p[0].min(ant_ini - 2);
                        p[1] = p[1].max(agora_ts + 5);
                    })
                    .or_insert([ant_ini - 2, agora_ts + 5]);
            }
            novas_conversas.push(ant_cid);
            alterou = true;
        }
    }

    if novos_abertos != estado.logs_abertos {
        estado.logs_abertos = novos_abertos;
        alterou = true;
    }

    if !novas_conversas.is_empty() {
        propagar_subagentes(pasta_brain, estado, &novas_conversas);
    }

    if maior_mtime > estado.ultimo_scan_logs {
        estado.ultimo_scan_logs = maior_mtime;
        alterou = true;
    }

    alterou
}

fn propagar_subagentes(pasta_brain: &Path, estado: &mut EstadoUsoApi, sementes: &[String]) {
    let re_sub = Regex::new(r#""conversationId"\s*:\s*"([0-9a-f-]{36})""#)
        .expect("regex de subagente no transcript");
    let mut fila = sementes.to_vec();
    let mut visitados = std::collections::HashSet::new();

    while let Some(cid) = fila.pop() {
        if !visitados.insert(cid.clone()) {
            continue;
        }
        let Some(janelas_pai) = estado.janelas.get(&cid).cloned() else {
            continue;
        };
        let transcript = pasta_brain
            .join(&cid)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let Ok(arquivo) = fs::File::open(transcript) else {
            continue;
        };
        for linha in BufReader::new(arquivo).lines().map_while(Result::ok) {
            if !linha.contains("conversationId") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&linha) else {
                continue;
            };
            let Some(ts) = v
                .get("created_at")
                .and_then(|c| c.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp())
            else {
                continue;
            };
            let Some(janela_fim) = janelas_pai
                .iter()
                .find(|[a, b]| ts >= *a && ts <= *b)
                .map(|[_, b]| *b)
            else {
                continue;
            };
            let texto_conteudo = v.get("content").and_then(|c| c.as_str()).unwrap_or("");
            for cap in re_sub.captures_iter(texto_conteudo) {
                let sub_cid = cap[1].to_string();
                adicionar_janela(&mut estado.janelas, &sub_cid, ts - 2, janela_fim);
                fila.push(sub_cid);
            }
        }
    }
}

/// Preço por 1 milhão de tokens em USD: (entrada, saída, cache_read).
pub fn preco_modelo_usd(modelo: Option<&str>) -> Option<(f64, f64, f64)> {
    let m = modelo.unwrap_or("").to_ascii_lowercase();
    if m.contains("claude") || m.contains("gpt") {
        return None;
    }
    if m.contains("carbon") || m.contains("argon") {
        Some((4.0, 20.0, 0.20))
    } else if m.contains("neon") {
        Some((3.0, 15.0, 0.15))
    } else if m.contains("hydrogen") {
        Some((1.5, 7.5, 0.075))
    } else if m.contains("3.1-pro") {
        Some((2.0, 12.0, 0.20))
    } else if m.contains("flash-lite") {
        Some((0.5, 3.0, 0.05))
    } else if m.contains("flash") {
        Some((4.0, 20.0, 0.20))
    } else {
        Some((1.5, 7.5, 0.075))
    }
}

pub fn calcular_uso_gemini_api(
    pasta_brain: &Path,
    estado: &EstadoUsoApi,
    desde_timestamp: i64,
) -> ResumoUsoApi {
    let mut resumo = ResumoUsoApi::default();

    for (cid, janelas) in &estado.janelas {
        let aberta = estado.janelas_abertas.get(cid).copied();
        let tem_no_periodo = janelas.iter().any(|[_, b]| *b >= desde_timestamp)
            || aberta.map(|[_, b]| b >= desde_timestamp).unwrap_or(false);
        if !tem_no_periodo {
            continue;
        }
        let transcript = pasta_brain
            .join(cid)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let Ok(meta) = fs::metadata(&transcript) else {
            continue;
        };
        if let Ok(modificado) = meta.modified() {
            let mtime = modificado
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if mtime < desde_timestamp {
                continue;
            }
        }
        let Ok(arquivo) = fs::File::open(&transcript) else {
            continue;
        };
        let mut ultimo_modelo: Option<String> = None;
        for linha in BufReader::new(arquivo).lines().map_while(Result::ok) {
            let eh_planner = linha.contains("\"PLANNER_RESPONSE\"");
            let eh_checkpoint = !eh_planner && linha.contains("\"CHECKPOINT\"");
            if !eh_planner && !eh_checkpoint {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&linha) else {
                continue;
            };
            let tipo = v.get("type").and_then(|t| t.as_str());
            if !matches!(tipo, Some("PLANNER_RESPONSE" | "CHECKPOINT")) {
                continue;
            }
            let Some(ts) = v
                .get("created_at")
                .and_then(|c| c.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp())
            else {
                continue;
            };
            let dentro_janela = janelas.iter().any(|[a, b]| ts >= *a && ts <= *b)
                || aberta.map(|[a, b]| ts >= a && ts <= b).unwrap_or(false);

            let modelo_linha = v.get("model").and_then(|m| m.as_str());
            if let Some(m) = modelo_linha {
                // Só propaga modelos Gemini através de fronteiras de janela para
                // não contaminar uma sessão `-api` com turnos Claude via OAuth.
                if dentro_janela || preco_modelo_usd(Some(m)).is_some() {
                    ultimo_modelo = Some(m.to_string());
                } else {
                    ultimo_modelo = None;
                }
            }

            if ts < desde_timestamp || !dentro_janela {
                continue;
            }
            if tipo == Some("CHECKPOINT")
                && v.get("input_tokens").is_none()
                && v.get("output_tokens").is_none()
            {
                continue;
            }
            let modelo_efetivo = modelo_linha.or(ultimo_modelo.as_deref());
            let Some((pin, pout, pcache)) = preco_modelo_usd(modelo_efetivo) else {
                continue;
            };
            let tin = v.get("input_tokens").and_then(|t| t.as_u64()).unwrap_or(0);
            let tout = v.get("output_tokens").and_then(|t| t.as_u64()).unwrap_or(0);
            let tcache = v
                .get("cache_read_tokens")
                .and_then(|t| t.as_u64())
                .unwrap_or(0);

            resumo.requisicoes += 1;
            resumo.tokens_entrada += tin;
            resumo.tokens_saida += tout;
            resumo.tokens_cache += tcache;
            resumo.custo_usd += (tin as f64 / 1_000_000.0 * pin)
                + (tout as f64 / 1_000_000.0 * pout)
                + (tcache as f64 / 1_000_000.0 * pcache);
        }
    }

    resumo
}

fn offset_pst() -> FixedOffset {
    FixedOffset::west_opt(8 * 3600).expect("offset PST")
}

pub fn inicio_periodo_padrao(tier: TierApi, agora: DateTime<Local>) -> i64 {
    let pst = agora.with_timezone(&offset_pst());
    let data = match tier {
        TierApi::Gratuito => pst.date_naive(),
        TierApi::Payg => {
            NaiveDate::from_ymd_opt(pst.year(), pst.month(), 1).unwrap_or(pst.date_naive())
        }
    };
    let Some(ndt) = data.and_hms_opt(0, 0, 0) else {
        return 0;
    };
    offset_pst()
        .from_local_datetime(&ndt)
        .earliest()
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// Calcula `(corte_timestamp, usado_inicial_efetivo, tem_periodo_custom)`
/// redefinindo `usado_inicial` automaticamente no início de cada mês (PST).
pub fn periodo_efetivo(cfg: &ConfigApiGemini, agora: DateTime<Local>) -> (i64, f64, bool) {
    if let Some(ts_inicio) = cfg.data_inicio {
        let agora_pst = agora.with_timezone(&offset_pst());
        if let Some(ini_utc) = DateTime::from_timestamp(ts_inicio, 0) {
            let ini_pst = ini_utc.with_timezone(&offset_pst());
            if (agora_pst.year(), agora_pst.month()) > (ini_pst.year(), ini_pst.month()) {
                return (inicio_periodo_padrao(cfg.tier, agora), 0.0, false);
            }
        }
        return (ts_inicio, cfg.usado_inicial, true);
    }
    (
        inicio_periodo_padrao(cfg.tier, agora),
        cfg.usado_inicial,
        false,
    )
}

fn formatar_valor_moeda(moeda: &str, valor: f64, espaco: bool) -> String {
    let sep = if espaco { " " } else { "" };
    if valor >= 100.0 {
        format!("{moeda}{sep}{:.0}", valor)
    } else {
        format!("{moeda}{sep}{:.2}", valor).replace('.', ",")
    }
}

fn formatar_usado_curto(moeda: &str, valor: f64) -> String {
    let com_espaco = formatar_valor_moeda(moeda, valor, true);
    if com_espaco.chars().count() <= 7 {
        return com_espaco;
    }
    let sem_espaco = formatar_valor_moeda(moeda, valor, false);
    if sem_espaco.chars().count() <= 7 {
        return sem_espaco;
    }
    let int_espaco = format!("{moeda} {:.0}", valor);
    if int_espaco.chars().count() <= 7 {
        return int_espaco;
    }
    format!("{moeda}{:.0}", valor).chars().take(7).collect()
}

fn formatar_tokens_curto(total: u64) -> String {
    if total >= 1_000_000 {
        format!("{:.1}M tok", total as f64 / 1_000_000.0).replace('.', ",")
    } else if total >= 1_000 {
        format!("{}k tok", total / 1_000)
    } else {
        format!("{total} tok")
    }
}

fn formatar_detalhe_gasto(cfg: &ConfigApiGemini, resumo: &ResumoUsoApi, periodo: &str) -> String {
    let valor = cfg.usado_inicial + resumo.custo_usd * cfg.cotacao_usd;
    let total_tokens = resumo.tokens_entrada + resumo.tokens_saida + resumo.tokens_cache;

    let candidatos = [
        format!(
            "~{} · {} req ({})",
            formatar_valor_moeda(&cfg.moeda, valor, true),
            resumo.requisicoes,
            periodo
        ),
        format!(
            "~{} · {} req",
            formatar_valor_moeda(&cfg.moeda, valor, true),
            resumo.requisicoes
        ),
        format!(
            "~{} · {}",
            formatar_valor_moeda(&cfg.moeda, valor, false),
            formatar_tokens_curto(total_tokens)
        ),
        format!(
            "~{} ({})",
            formatar_valor_moeda(&cfg.moeda, valor, true),
            periodo
        ),
    ];

    for c in candidatos {
        if c.chars().count() <= 23 {
            return c;
        }
    }
    format!("~{}", formatar_valor_moeda(&cfg.moeda, valor, false))
        .chars()
        .take(23)
        .collect()
}

pub fn criar_grupo_api_gemini(
    cfg: &ConfigApiGemini,
    resumo: &ResumoUsoApi,
    usado_inicial_efetivo: f64,
    tem_periodo_custom: bool,
) -> Grupo {
    let periodo = match (tem_periodo_custom, cfg.tier) {
        (true, _) => "período",
        (false, TierApi::Gratuito) => "hoje",
        (false, TierApi::Payg) => "mês",
    };

    if let Some(limite) = cfg.limite.filter(|l| *l > 0.0) {
        let usado_total = usado_inicial_efetivo + resumo.custo_usd * cfg.cotacao_usd;
        let pct_usado = ((usado_total / limite) * 100.0).round().clamp(0.0, 100.0) as u32;
        let detalhe = formatar_usado_curto(&cfg.moeda, usado_total);
        return Grupo {
            nome: "API".to_string(),
            janelas: vec![Janela {
                rotulo: "Limite".to_string(),
                usado: pct_usado,
                renova: None,
                detalhe: Some(detalhe),
            }],
        };
    }

    if cfg.tier == TierApi::Gratuito {
        if let Some(lim_rpd) = cfg.limite_rpd.filter(|l| *l > 0) {
            let pct_usado = ((resumo.requisicoes as f64 / lim_rpd as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u32;
            let detalhe = format!("{}/{}", resumo.requisicoes, lim_rpd)
                .chars()
                .take(7)
                .collect();
            return Grupo {
                nome: "API".to_string(),
                janelas: vec![Janela {
                    rotulo: "Diário".to_string(),
                    usado: pct_usado,
                    renova: None,
                    detalhe: Some(detalhe),
                }],
            };
        }

        let total_tokens = resumo.tokens_entrada + resumo.tokens_saida + resumo.tokens_cache;
        let detalhe = format!(
            "Grátis · {} req · {}",
            resumo.requisicoes,
            formatar_tokens_curto(total_tokens)
        );
        let detalhe_cortado = if detalhe.chars().count() <= 23 {
            detalhe
        } else {
            format!("Grátis · {} req ({})", resumo.requisicoes, periodo)
                .chars()
                .take(23)
                .collect()
        };
        return Grupo {
            nome: "API".to_string(),
            janelas: vec![Janela {
                rotulo: "Grátis".to_string(),
                usado: 0,
                renova: None,
                detalhe: Some(detalhe_cortado),
            }],
        };
    }

    let mut cfg_efetiva = cfg.clone();
    cfg_efetiva.usado_inicial = usado_inicial_efetivo;
    let detalhe = formatar_detalhe_gasto(&cfg_efetiva, resumo, periodo);
    Grupo {
        nome: "API".to_string(),
        janelas: vec![Janela {
            rotulo: "Gasto".to_string(),
            usado: 0,
            renova: None,
            detalhe: Some(detalhe),
        }],
    }
}

pub fn ler_config_json(base: &Path) -> Option<serde_json::Value> {
    fs::read_to_string(base.join("config.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

pub fn deve_estar_ativo(base: &Path) -> bool {
    let cfg_json = ler_config_json(base);
    let bloco_api = cfg_json.as_ref().and_then(|v| v.get("api_gemini"));
    let cfg = ConfigApiGemini::de_json(bloco_api);
    match cfg.ativo {
        Some(false) => false,
        Some(true) => true,
        None => {
            if chave_gemini_configurada() {
                return true;
            }
            !carregar_estado(base).janelas.is_empty()
        }
    }
}

pub fn consultar_grupo_api_gemini(base: &Path, agora: DateTime<Local>) -> Option<Grupo> {
    let cfg_json = ler_config_json(base);
    let bloco_api = cfg_json.as_ref().and_then(|v| v.get("api_gemini"));
    let cfg = ConfigApiGemini::de_json(bloco_api);
    if cfg.ativo == Some(false) {
        return None;
    }

    let mut estado = carregar_estado(base);
    if let Some(home) = crate::platform::pasta_usuario() {
        let cli_dir = home.join(".gemini").join("antigravity-cli");
        let pasta_logs = cli_dir.join("log");
        let pasta_brain = cli_dir.join("brain");
        if atualizar_estado_com_logs(&pasta_logs, &pasta_brain, &mut estado) {
            salvar_estado(base, &estado);
        }
    }

    let ativo = match cfg.ativo {
        Some(true) => true,
        Some(false) => false,
        None => chave_gemini_configurada() || !estado.janelas.is_empty(),
    };
    if !ativo {
        return None;
    }

    let (corte, usado_inicial_efetivo, tem_periodo_custom) = periodo_efetivo(&cfg, agora);

    let resumo = crate::platform::pasta_usuario()
        .map(|h| h.join(".gemini").join("antigravity-cli").join("brain"))
        .map(|brain| calcular_uso_gemini_api(&brain, &estado, corte))
        .unwrap_or_default();

    Some(criar_grupo_api_gemini(
        &cfg,
        &resumo,
        usado_inicial_efetivo,
        tem_periodo_custom,
    ))
}

pub fn atualizar_grupo_no_provedor(
    base: &Path,
    prov: &mut crate::cotas::Provedor,
    agora: DateTime<Local>,
) {
    let cfg_json = ler_config_json(base);
    let usa_api_gemini_explicito = cfg_json
        .as_ref()
        .and_then(|v| v.get("api_gemini"))
        .is_some();
    if !usa_api_gemini_explicito
        && crate::cotas::ConfigCreditosGcp::de_json(
            cfg_json.as_ref().and_then(|v| v.get("creditos_gcp")),
        )
        .is_some()
    {
        return;
    }
    prov.grupos
        .retain(|g| g.nome != "API" && g.nome != "Gemini API");
    if let Some(grupo) = consultar_grupo_api_gemini(base, agora) {
        if prov.grupos.is_empty() {
            prov.erro = None;
        }
        prov.grupos.push(grupo);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(nome: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("voz-{nome}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn test_atualizar_estado_filtra_apenas_sessoes_gemini_api_key() {
        let pasta = temp_dir("logs-api");
        let logs = pasta.join("log");
        let brain = pasta.join("brain");
        fs::create_dir_all(&logs).unwrap();

        let log_oauth = "I1218 09:20:00.100000       1 server_oauth.go:382] applyAuthResult: email=user@example.com, authMethod=consumer, quotaProject=\n\
I1218 09:20:01.100000       1 server.go:1585] Starting conversation update stream for 11111111-1111-1111-1111-111111111111\n\
I1218 09:21:00.100000       1 common.go:575] CLI program exited, shutting down\n";

        let log_api = "I1218 09:30:00.100000       1 cli_setting_manager.go:118] permissions=[giant]\n\
I1218 09:30:00.200000       1 server_oauth.go:382] applyAuthResult: email=, authMethod=gemini_api_key, quotaProject=\n\
I1218 09:30:01.100000       1 common.go:496] Resuming conversation 22222222-2222-2222-2222-222222222222\n\
I1218 09:35:00.100000       1 common.go:575] CLI program exited, shutting down\n";

        fs::write(logs.join("cli-20261218_092000.log"), log_oauth).unwrap();
        fs::write(logs.join("cli-20261218_093000.log"), log_api).unwrap();

        let mut estado = EstadoUsoApi::default();
        let mudou = atualizar_estado_com_logs(&logs, &brain, &mut estado);
        assert!(mudou);
        assert!(!estado
            .janelas
            .contains_key("11111111-1111-1111-1111-111111111111"));
        let janelas_api = estado
            .janelas
            .get("22222222-2222-2222-2222-222222222222")
            .expect("deve registrar conversa com gemini_api_key");
        assert_eq!(janelas_api.len(), 1);

        let _ = fs::remove_dir_all(&pasta);
    }

    #[test]
    fn test_calcular_uso_separa_oauth_e_aplica_preco_por_modelo() {
        let pasta = temp_dir("calc-api");
        let logs = pasta.join("log");
        let brain = pasta.join("brain");
        let conv_dir = brain
            .join("22222222-2222-2222-2222-222222222222")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&conv_dir).unwrap();

        let t_oauth = Local
            .with_ymd_and_hms(2026, 12, 18, 9, 10, 0)
            .unwrap()
            .to_rfc3339();
        let t_api = Local
            .with_ymd_and_hms(2026, 12, 18, 9, 32, 0)
            .unwrap()
            .to_rfc3339();

        let log_api = "I1218 09:30:00.200000       1 server_oauth.go:382] applyAuthResult: email=, authMethod=gemini_api_key, quotaProject=\n\
I1218 09:30:01.100000       1 server.go:2274] Sending user message to conversation 22222222-2222-2222-2222-222222222222\n\
I1218 09:35:00.100000       1 common.go:575] CLI program exited, shutting down\n";
        fs::write(logs.join("cli-20261218_093000.log"), log_api).unwrap();

        let turno_oauth = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "created_at": t_oauth,
            "model": "gemini-4-neon-xhigh",
            "input_tokens": 1_000_000,
            "output_tokens": 100_000,
            "cache_read_tokens": 0
        })
        .to_string();
        let turno_api_neon = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "created_at": t_api,
            "model": "gemini-4-neon-xhigh",
            "input_tokens": 100_000,
            "output_tokens": 10_000,
            "cache_read_tokens": 0
        })
        .to_string();
        let turno_api_claude = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "created_at": t_api,
            "model": "claude-opus-5-5-high",
            "input_tokens": 500_000,
            "output_tokens": 50_000,
            "cache_read_tokens": 0
        })
        .to_string();

        fs::write(
            conv_dir.join("transcript.jsonl"),
            format!("{turno_oauth}\n{turno_api_neon}\n{turno_api_claude}\n"),
        )
        .unwrap();

        let mut estado = EstadoUsoApi::default();
        atualizar_estado_com_logs(&logs, &brain, &mut estado);

        let inicio = Local
            .with_ymd_and_hms(2026, 12, 18, 0, 0, 0)
            .unwrap()
            .timestamp();
        let resumo = calcular_uso_gemini_api(&brain, &estado, inicio);
        assert_eq!(resumo.requisicoes, 1);
        assert_eq!(resumo.tokens_entrada, 100_000);
        assert_eq!(resumo.tokens_saida, 10_000);
        // Neon: 0.1M * $3 + 0.01M * $15 = $0.30 + $0.15 = $0.45
        assert!((resumo.custo_usd - 0.45).abs() < 0.0001);

        let _ = fs::remove_dir_all(&pasta);
    }

    #[test]
    fn test_calcular_uso_inclui_checkpoint_com_modelo_ativo() {
        let pasta = temp_dir("ckpt-api");
        let logs = pasta.join("log");
        let brain = pasta.join("brain");
        let conv_id = "33333333-3333-3333-3333-333333333333";
        let conv_dir = brain.join(conv_id).join(".system_generated").join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(&conv_dir).unwrap();

        let t_oauth_claude = Local
            .with_ymd_and_hms(2026, 12, 18, 9, 5, 0)
            .unwrap()
            .to_rfc3339();
        let t_api_neon = Local
            .with_ymd_and_hms(2026, 12, 18, 9, 31, 0)
            .unwrap()
            .to_rfc3339();
        let t_ckpt_neon = Local
            .with_ymd_and_hms(2026, 12, 18, 9, 32, 0)
            .unwrap()
            .to_rfc3339();
        let t_ckpt_claude = Local
            .with_ymd_and_hms(2026, 12, 18, 9, 33, 0)
            .unwrap()
            .to_rfc3339();

        let log_api = format!(
            "I1218 09:30:00.200000       1 server_oauth.go:382] applyAuthResult: email=, authMethod=gemini_api_key, quotaProject=\n\
I1218 09:30:01.100000       1 server.go:2274] Sending user message to conversation {conv_id}\n\
I1218 09:35:00.100000       1 common.go:575] CLI program exited, shutting down\n"
        );
        fs::write(logs.join("cli-20261218_093000.log"), log_api).unwrap();

        let linhas = [
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "created_at": t_oauth_claude,
                "model": "claude-opus-5-5-high",
                "input_tokens": 500_000,
                "output_tokens": 50_000
            })
            .to_string(),
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "created_at": t_api_neon,
                "model": "gemini-4-neon-xhigh",
                "input_tokens": 100_000,
                "output_tokens": 10_000,
                "cache_read_tokens": 0
            })
            .to_string(),
            // Compactação após turno Neon não traz "model", deve herdar Neon ($3 / $15 / $0,15).
            serde_json::json!({
                "type": "CHECKPOINT",
                "created_at": t_ckpt_neon,
                "input_tokens": 10_000,
                "output_tokens": 10_000,
                "cache_read_tokens": 1_000_000
            })
            .to_string(),
            // Turno Claude seguido de CHECKPOINT dentro da janela: ambos ignorados.
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "created_at": t_ckpt_claude,
                "model": "claude-opus-5-5-high",
                "input_tokens": 200_000,
                "output_tokens": 20_000
            })
            .to_string(),
            serde_json::json!({
                "type": "CHECKPOINT",
                "created_at": t_ckpt_claude,
                "input_tokens": 50_000,
                "output_tokens": 10_000
            })
            .to_string(),
        ];
        fs::write(conv_dir.join("transcript.jsonl"), linhas.join("\n") + "\n").unwrap();

        let mut estado = EstadoUsoApi::default();
        atualizar_estado_com_logs(&logs, &brain, &mut estado);

        let inicio = Local
            .with_ymd_and_hms(2026, 12, 18, 9, 31, 30)
            .unwrap()
            .timestamp();
        // Corte após t_api_neon para provar que t_ckpt_neon ainda herda Neon atravessando o corte.
        let resumo = calcular_uso_gemini_api(&brain, &estado, inicio);
        assert_eq!(resumo.requisicoes, 1);
        assert_eq!(resumo.tokens_entrada, 10_000);
        assert_eq!(resumo.tokens_saida, 10_000);
        assert_eq!(resumo.tokens_cache, 1_000_000);
        // Neon: 0.01M * $3 + 0.01M * $15 + 1M * $0.15 = $0.03 + $0.15 + $0.15 = $0.33
        assert!((resumo.custo_usd - 0.33).abs() < 0.0001);

        let _ = fs::remove_dir_all(&pasta);
    }

    #[test]
    fn test_estado_sobrevive_a_remocao_de_logs_e_persiste_em_disco() {
        let pasta = temp_dir("persist-api");
        let mut estado = EstadoUsoApi {
            ultimo_scan_logs: 1_797_597_600,
            logs_abertos: vec!["cli-20261218_093713.log".to_string()],
            janelas: BTreeMap::new(),
            janelas_abertas: BTreeMap::new(),
        };
        adicionar_janela(
            &mut estado.janelas,
            "22222222-2222-2222-2222-222222222222",
            100,
            200,
        );
        adicionar_janela(
            &mut estado.janelas,
            "22222222-2222-2222-2222-222222222222",
            150,
            300,
        );
        salvar_estado(&pasta, &estado);

        let carregado = carregar_estado(&pasta);
        assert_eq!(carregado.ultimo_scan_logs, 1_797_597_600);
        assert_eq!(
            carregado.logs_abertos,
            vec!["cli-20261218_093713.log".to_string()]
        );
        assert_eq!(
            carregado
                .janelas
                .get("22222222-2222-2222-2222-222222222222")
                .cloned(),
            Some(vec![[100, 300]])
        );

        let _ = fs::remove_dir_all(&pasta);
    }

    #[test]
    fn test_criar_grupo_api_gemini_sem_teto_e_com_limite() {
        let resumo = ResumoUsoApi {
            requisicoes: 64,
            tokens_entrada: 250_000,
            tokens_saida: 35_000,
            tokens_cache: 4_750_000,
            custo_usd: 1.91,
        };

        let sem_teto = ConfigApiGemini::de_json(None);
        let g_livre = criar_grupo_api_gemini(&sem_teto, &resumo, 0.0, false);
        assert_eq!(g_livre.nome, "API");
        assert_eq!(g_livre.janelas[0].rotulo, "Gasto");
        assert_eq!(
            g_livre.janelas[0].detalhe.as_deref(),
            Some("~$ 1,91 · 64 req (mês)")
        );

        let com_teto_json = serde_json::json!({
            "ativo": true,
            "limite": 90.0,
            "usado_inicial": 19.24,
            "moeda": "R$",
            "cotacao_usd": 5.935
        });
        let com_teto = ConfigApiGemini::de_json(Some(&com_teto_json));
        let g_teto = criar_grupo_api_gemini(
            &com_teto,
            &ResumoUsoApi::default(),
            com_teto.usado_inicial,
            true,
        );
        assert_eq!(g_teto.nome, "API");
        assert_eq!(g_teto.janelas[0].rotulo, "Limite");
        assert_eq!(g_teto.janelas[0].usado, 21);
        assert_eq!(g_teto.janelas[0].detalhe.as_deref(), Some("R$19,24"));

        let gratuito_json = serde_json::json!({
            "tier": "free",
            "limite_rpd": 250
        });
        let gratuito = ConfigApiGemini::de_json(Some(&gratuito_json));
        let g_free = criar_grupo_api_gemini(&gratuito, &resumo, 0.0, false);
        assert_eq!(g_free.janelas[0].rotulo, "Diário");
        assert_eq!(g_free.janelas[0].usado, 26);
        assert_eq!(g_free.janelas[0].detalhe.as_deref(), Some("64/250"));
    }

    #[test]
    fn test_periodo_efetivo_zera_usado_inicial_na_virada_do_mes_pst() {
        let cfg_json = serde_json::json!({
            "ativo": true,
            "limite": 90.0,
            "usado_inicial": 19.24,
            "moeda": "R$",
            "cotacao_usd": 5.935,
            "data_inicio": "2026-12-18T12:56:07Z"
        });
        let cfg = ConfigApiGemini::de_json(Some(&cfg_json));

        let mesmo_mes = Local.with_ymd_and_hms(2026, 12, 31, 20, 0, 0).unwrap();
        let (corte1, ini1, custom1) = periodo_efetivo(&cfg, mesmo_mes);
        assert_eq!(corte1, cfg.data_inicio.unwrap());
        assert!((ini1 - 19.24).abs() < 0.001);
        assert!(custom1);

        // 2027-01-01 05:01 BRT = 2027-01-01 00:01 PST -> já virou o mês em PST!
        let virada = DateTime::parse_from_rfc3339("2027-01-01T08:01:00Z")
            .unwrap()
            .with_timezone(&Local);
        let (corte2, ini2, custom2) = periodo_efetivo(&cfg, virada);
        assert!(corte2 > corte1);
        assert_eq!(ini2, 0.0);
        assert!(!custom2);
    }
}
