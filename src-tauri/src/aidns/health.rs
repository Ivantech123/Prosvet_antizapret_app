use super::*;
use serde::Serialize;

const SERVICES: [(&str, &str); 4] = [
    ("ChatGPT", "chatgpt.com"),
    ("Gemini", "gemini.google.com"),
    ("Claude", "claude.ai"),
    ("Grok", "grok.com"),
];

#[derive(Clone, Debug, Serialize)]
pub struct Sample {
    pub id: String,
    pub provider: String,
    pub checks: Vec<Check>,
    pub at: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    name: &'static str,
    ok: bool,
    code: Option<u16>,
    detail: String,
    ms: u64,
}

impl Sample {
    pub fn score(&self) -> usize {
        self.checks.iter().filter(|c| c.ok).count()
    }
}

fn classify(code: u16) -> (bool, String) {
    let message = match code {
        200..=299 => "Сайт ответил",
        300..=399 => "Перенаправление — проверьте в браузере",
        401 => "Нужна авторизация",
        403 => "Доступ отклонён — откройте сайт в браузере",
        429 => "Лимит запросов — повторите позже",
        500..=599 => "Ошибка сервера — повторите позже",
        _ => "Доступ не подтверждён",
    };
    ((200..300).contains(&code), format!("{message} · HTTP {code}"))
}

async fn check_host(client: &reqwest::Client, resolver: &Resolver, host: &str) -> (Option<u16>, String) {
    let q = query(host, 1);
    let ip = match answer(&q, client, resolver).await.ok()
        .and_then(|r| parse_answer(&r, &(host.to_owned(), 1))) {
        Some((_, ip)) if !ip.is_private() && !ip.is_loopback() && !ip.is_unspecified()
            && !ip.is_link_local() && !ip.is_multicast() && !ip.is_broadcast() => ip,
        _ => return (None, "Ошибка DNS — проверьте провайдера".into()),
    };
    let Ok(http) = reqwest::Client::builder().no_proxy()
        .resolve(host, (ip, 443).into())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5)).build() else {
        return (None, "Ошибка HTTP-клиента".into());
    };
    match http.get(format!("https://{host}/")).send().await {
        Ok(r) => {
            let code = r.status().as_u16();
            let detail = if r.headers().get("cf-mitigated").is_some_and(|v| v == "challenge") {
                format!("Требуется проверка браузера · HTTP {code}")
            } else if r.status().is_redirection() {
                let target = r.headers().get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok()).and_then(|v| r.url().join(v).ok());
                let message = match target.as_ref().and_then(|url| url.host_str()) {
                    Some("accounts.google.com") => "Переход ко входу Google",
                    Some(domain) if domain == host => "Переход внутри сайта",
                    _ => "Перенаправление — проверьте в браузере",
                };
                format!("{message} · HTTP {code}")
            } else {
                classify(code).1
            };
            (Some(code), detail)
        }
        Err(e) if e.is_timeout() => (None, "Сайт не ответил за 5 секунд".into()),
        Err(_) => (None, "Не удалось установить HTTPS-соединение".into()),
    }
}

async fn measure(url: &str, client: &reqwest::Client, at: u64) -> Sample {
    let resolver = Resolver { urls: vec![url.into()], cache: Mutex::default() };
    let checks = futures::future::join_all(SERVICES.into_iter().map(|(name, host)| {
        let r = &resolver;
        async move {
            let start = Instant::now();
            let (code, detail) = check_host(client, r, host).await;
            Check { name, ok: matches!(code, Some(200..=299)), code, detail, ms: start.elapsed().as_millis() as u64 }
        }
    })).await;
    let id = PROVIDERS.iter().chain(OPTIONAL).find(|p| p.2 == url).map_or("", |p| p.0);
    Sample { id: id.into(), provider: provider_name(url).into(), checks, at }
}

pub async fn compare() -> Result<Vec<Sample>> {
    let client = doh_client()?;
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let mut samples = futures::future::join_all(
        PROVIDERS.iter().chain(OPTIONAL).map(|p| measure(p.2, &client, at))
    ).await;
    samples.sort_by_key(|s| std::cmp::Reverse((
        s.score(), s.checks.iter().filter(|c| c.code.is_some()).count()
    )));
    Ok(samples)
}

impl AiDns {
    pub async fn diagnose(&self, auto: bool, at: u64) -> Result<Sample> {
        let current = self.order.lock().unwrap().clone();
        let url = current.urls.first().context("Нет провайдера DNS")?;
        let client = doh_client()?;
        let mut best = measure(url, &client, at).await;
        if auto && best.score() < SERVICES.len() {
            for other in current.urls.iter().skip(1) {
                let candidate = measure(other, &client, at).await;
                if candidate.score() > best.score() {
                    let mut guard = self.order.lock().unwrap();
                    if !Arc::ptr_eq(&current, &guard) { bail!("Настройки изменились"); }
                    let mut urls = current.urls.clone();
                    urls.sort_by_key(|u| u != other);
                    *guard = Arc::new(Resolver { urls, cache: Mutex::default() });
                    drop(guard);
                    ps("Clear-DnsClientCache -ErrorAction Stop")
                        .context("Не удалось обновить кэш DNS Windows")?;
                    best = candidate;
                    break;
                }
            }
        }
        Ok(best)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "Запрашивает внешние DNS и главные страницы четырёх сервисов"]
    async fn live_providers() {
        let client = doh_client().unwrap();
        let extra = std::env::var("PROSVET_TEST_DOH").unwrap_or_default();
        let urls: Vec<_> = PROVIDERS.iter().chain(OPTIONAL).map(|p| p.2).chain(extra.split_whitespace()).collect();
        for group in urls.chunks(4) {
            let samples = futures::future::join_all(group.iter().map(|url| measure(url, &client, 0))).await;
            for (url, sample) in group.iter().zip(samples) {
                println!("{} {}", url, sample.checks.iter().map(|c| c.detail.as_str()).collect::<Vec<_>>().join(" | "));
            }
        }
    }

    #[test]
    fn only_success_confirms_http_access() {
        assert!(classify(200).0);
        for code in [302, 401, 403, 429, 500, 503] {
            assert!(!classify(code).0);
        }
    }
}
