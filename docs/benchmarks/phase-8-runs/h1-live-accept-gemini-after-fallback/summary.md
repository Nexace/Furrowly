# Live acceptance

333 URLs. Independent check: 315 accessible, 6 blocked, 12 unavailable.

- Usable among accessible: 270/315 = 85.7%
- of which verified against an independent text reference: 244/281 = 86.8%; word-count-only: 26/34
- Unconditional usable over all URLs: 272/333 = 81.7%
- fetch wall time p50 0.45 s, p95 1.81 s; CPU p50 0.04 s, p95 0.06 s; peak RSS max 36 MB; extracted words median 6806

| category | URLs | accessible | blocked | unavailable | usable / accessible |
|---|---|---|---|---|---|
| article | 100 | 93 | 6 | 1 | 83/93 |
| docs | 99 | 98 | 0 | 1 | 88/98 |
| js-heavy | 35 | 34 | 0 | 1 | 22/34 |
| multilingual | 61 | 61 | 0 | 0 | 52/61 |
| pdf | 38 | 29 | 0 | 9 | 25/29 |

## Reasons

- unavailable: http 404 x11
- blocked: http 403 x5
- unavailable: http 308 x1
- blocked: http 401 x1

## Accessible but not usable

- u031 docs https://developer.mozilla.org/en-US/docs/Web/HTML: coverage 0.56 
- u032 docs https://developer.mozilla.org/en-US/docs/Web/CSS: coverage 0.39 
- u033 docs https://developer.mozilla.org/en-US/docs/Web/JavaScript: coverage 0.39 
- u034 docs https://developer.mozilla.org/en-US/docs/Web/HTTP: coverage 0.57 
- u036 docs https://developer.mozilla.org/en-US/docs/Web/HTTP/Methods: coverage 0.21 
- u037 docs https://developer.mozilla.org/en-US/docs/Web/API/Fetch_API: coverage 0.45 
- u042 docs https://developer.mozilla.org/en-US/docs/Learn_web_development: coverage 0.39 
- u075 docs https://www.postgresql.org/docs/current/indexes.html: coverage 0.39 
- u081 docs https://www.postgresql.org/docs/current/textsearch.html: under 100 words 
- u082 docs https://www.postgresql.org/docs/current/performance-tips.html: coverage 0.28 
- u106 js-heavy https://tailwindcss.com/docs/installation: coverage 0.34 
- u110 js-heavy https://nodejs.org/en/learn/getting-started/introduction-to-nodejs: coverage 0.56 
- u111 js-heavy https://kubernetes.io/docs/concepts/overview/: coverage 0.17 
- u115 js-heavy https://docs.github.com/en/get-started/start-your-journey/about-github-and-git: coverage 0.53 
- u116 js-heavy https://grafana.com/docs/grafana/latest/: coverage 0.24 
- u117 js-heavy https://developer.apple.com/documentation/swiftui: fetch exit 1 furrowly: the page has no extractable text
- u121 js-heavy https://tauri.app/start/: coverage 0.52 
- u122 js-heavy https://docs.astro.build/en/getting-started/: coverage 0.20 
- u123 js-heavy https://nuxt.com/docs/getting-started/introduction: fetch exit 1 furrowly: fetch error: HTTP status 404
- u124 js-heavy https://remix.run/docs/en/main: under 100 words 
- u127 js-heavy https://webpack.js.org/concepts/: coverage 0.55 
- u128 js-heavy https://expressjs.com/en/starter/installing.html: coverage 0.56 
- u167 article https://creativecommons.org/licenses/by/4.0/: coverage 0.58 
- u168 article https://opensource.org/license/mit: coverage 0.24 
- u171 article https://www.w3.org/TR/html52/: coverage 0.04 
- u176 article https://www.nasa.gov/missions/: coverage 0.30 
- u177 article https://www.nist.gov/cyberframework: coverage 0.37 
- u178 article https://www.usa.gov/about-the-us: coverage 0.50 
- u181 article https://www.cdc.gov/flu/about/index.html: fetch exit 1 furrowly: fetch error: HTTP status 403
- u183 article https://www.nps.gov/yell/index.htm: coverage 0.50 
- u205 article https://engineering.fb.com/: coverage 0.43 
- u208 article https://github.blog/: coverage 0.44 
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
- u327 multilingual https://elpais.com/: fetch exit 1 furrowly: fetch error: HTTP status 403
- u328 multilingual https://www.asahi.com/: coverage 0.14 
- u331 multilingual https://www.bbc.com/hindi: coverage 0.33 
