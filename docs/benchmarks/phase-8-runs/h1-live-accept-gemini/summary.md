# Live acceptance

333 URLs. Independent check: 315 accessible, 6 blocked, 12 unavailable.

- Usable among accessible: 247/315 = 78.4%
- of which verified against an independent text reference: 222/282 = 78.7%; word-count-only: 25/33
- Unconditional usable over all URLs: 249/333 = 74.8%
- fetch wall time p50 0.46 s, p95 1.80 s; CPU p50 0.04 s, p95 0.06 s; peak RSS max 36 MB; extracted words median 6605

| category | URLs | accessible | blocked | unavailable | usable / accessible |
|---|---|---|---|---|---|
| article | 100 | 93 | 6 | 1 | 75/93 |
| docs | 99 | 98 | 0 | 1 | 85/98 |
| js-heavy | 35 | 34 | 0 | 1 | 15/34 |
| multilingual | 61 | 61 | 0 | 0 | 48/61 |
| pdf | 38 | 29 | 0 | 9 | 24/29 |

## Reasons

- unavailable: http 404 x10
- blocked: http 403 x5
- unavailable: http 308 x1
- blocked: http 401 x1
- unavailable: timeout x1

## Accessible but not usable

- u031 docs https://developer.mozilla.org/en-US/docs/Web/HTML: coverage 0.56 
- u032 docs https://developer.mozilla.org/en-US/docs/Web/CSS: coverage 0.39 
- u033 docs https://developer.mozilla.org/en-US/docs/Web/JavaScript: coverage 0.39 
- u034 docs https://developer.mozilla.org/en-US/docs/Web/HTTP: coverage 0.57 
- u036 docs https://developer.mozilla.org/en-US/docs/Web/HTTP/Methods: coverage 0.21 
- u037 docs https://developer.mozilla.org/en-US/docs/Web/API/Fetch_API: coverage 0.45 
- u042 docs https://developer.mozilla.org/en-US/docs/Learn_web_development: coverage 0.39 
- u065 docs https://git-scm.com/docs/git-rebase: coverage 0.59 
- u066 docs https://git-scm.com/docs/git-log: coverage 0.41 
- u072 docs https://git-scm.com/docs/git-stash: coverage 0.34 
- u075 docs https://www.postgresql.org/docs/current/indexes.html: coverage 0.39 
- u081 docs https://www.postgresql.org/docs/current/textsearch.html: under 100 words 
- u082 docs https://www.postgresql.org/docs/current/performance-tips.html: coverage 0.28 
- u103 js-heavy https://angular.dev/overview: coverage 0.32 
- u104 js-heavy https://svelte.dev/docs/svelte/overview: coverage 0.35 
- u106 js-heavy https://tailwindcss.com/docs/installation: coverage 0.34 
- u109 js-heavy https://www.typescriptlang.org/docs/: coverage 0.31 
- u110 js-heavy https://nodejs.org/en/learn/getting-started/introduction-to-nodejs: coverage 0.56 
- u111 js-heavy https://kubernetes.io/docs/concepts/overview/: coverage 0.17 
- u112 js-heavy https://learn.microsoft.com/en-us/dotnet/csharp/tour-of-csharp/: under 100 words 
- u113 js-heavy https://developer.chrome.com/docs/devtools: coverage 0.54 
- u115 js-heavy https://docs.github.com/en/get-started/start-your-journey/about-github-and-git: coverage 0.53 
- u116 js-heavy https://grafana.com/docs/grafana/latest/: coverage 0.21 
- u117 js-heavy https://developer.apple.com/documentation/swiftui: fetch exit 1 furrowly: the page has no extractable text
- u118 js-heavy https://stripe.com/docs/api: coverage 0.20 
- u119 js-heavy https://docs.docker.com/get-started/: fetch exit 1 furrowly: fetch error: unsupported content type
- u121 js-heavy https://tauri.app/start/: coverage 0.52 
- u122 js-heavy https://docs.astro.build/en/getting-started/: coverage 0.20 
- u124 js-heavy https://remix.run/docs/en/main: under 100 words 
- u127 js-heavy https://webpack.js.org/concepts/: coverage 0.55 
- u128 js-heavy https://expressjs.com/en/starter/installing.html: coverage 0.56 
- u129 js-heavy https://fastapi.tiangolo.com/tutorial/: coverage 0.52 
- u138 article https://en.wikipedia.org/wiki/BM25: coverage 0.31 
- u167 article https://creativecommons.org/licenses/by/4.0/: coverage 0.37 
- u168 article https://opensource.org/license/mit: coverage 0.24 
- u171 article https://www.w3.org/TR/html52/: coverage 0.04 
- u176 article https://www.nasa.gov/missions/: coverage 0.30 
- u177 article https://www.nist.gov/cyberframework: coverage 0.37 
- u178 article https://www.usa.gov/about-the-us: coverage 0.50 
- u181 article https://www.cdc.gov/flu/about/index.html: fetch exit 1 furrowly: fetch error: HTTP status 403
- u183 article https://www.nps.gov/yell/index.htm: coverage 0.30 
- u184 article https://www.loc.gov/about/: coverage 0.53 
- u198 article https://www.nature.com/nature/articles?type=news: coverage 0.01 
- u200 article https://phys.org/: coverage 0.29 
- u204 article https://blog.cloudflare.com/: coverage 0.41 
- u205 article https://engineering.fb.com/: coverage 0.17 
- u207 article https://stackoverflow.blog/: coverage 0.13 
- u208 article https://github.blog/: coverage 0.44 
- u209 article https://www.quantamagazine.org/: coverage 0.26 
- u212 article https://www.nationalgeographic.com/science: coverage 0.46 
- u256 pdf https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-63-3.pdf: fetch exit 1 furrowly: fetch error: request timed out
- u257 pdf https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf: fetch exit 1 furrowly: the page content could not be processed
- u266 pdf https://www.ecma-international.org/wp-content/uploads/ECMA-262_14th_edition_june_2023.pdf: fetch exit 1 furrowly: the page content could not be processed
- u268 pdf https://www.unicode.org/versions/Unicode15.0.0/UnicodeStandard-15.0.pdf: fetch exit 1 furrowly: the page content could not be processed
- u273 pdf https://www.govinfo.gov/content/pkg/CDOC-110hdoc50/pdf/CDOC-110hdoc50.pdf: fetch exit 1 furrowly: fetch error: request timed out
- u285 multilingual https://ko.wikipedia.org/wiki/%EC%84%9C%EC%9A%B8: coverage 0.26 
- u287 multilingual https://hi.wikipedia.org/wiki/%E0%A4%A6%E0%A4%BF%E0%A4%B2%E0%A5%8D%E0%A4%B2%E0%A5%80: coverage 0.04 
- u291 multilingual https://vi.wikipedia.org/wiki/H%C3%A0_N%E1%BB%99i: coverage 0.17 
- u311 multilingual https://ko.wikipedia.org/wiki/%EC%88%98%ED%95%99: coverage 0.35 
- u313 multilingual https://hi.wikipedia.org/wiki/%E0%A4%97%E0%A4%A3%E0%A4%BF%E0%A4%A4: coverage 0.03 
- u317 multilingual https://vi.wikipedia.org/wiki/To%C3%A1n_h%E1%BB%8Dc: coverage 0.19 
- u325 multilingual https://www.lemonde.fr/: coverage 0.36 
- u326 multilingual https://www.spiegel.de/: coverage 0.09 
- u328 multilingual https://www.asahi.com/: coverage 0.16 
- u330 multilingual https://www.bbc.com/arabic: coverage 0.12 
- u331 multilingual https://www.bbc.com/hindi: coverage 0.33 
- u332 multilingual https://www.bbc.com/russian: coverage 0.30 
- u334 multilingual https://www.bbc.com/turkce: coverage 0.27 
