## Download the two models separately after install

No Furrowly download contains a model. Reranking and semantic search are off until you download the model each one needs, once, after you install:

```sh
furrowly models install minilm-l6-int8          # reranker
furrowly models install minilm-l6-embed-int8    # embeddings for semantic search
```

Each is about 24 MB and is checksum-verified. Then set `[rerank] enabled = true` and/or `[semantic] enabled = true` in `furrowly.toml`. Furrowly works without them; keyword search is the default. See [docs/install.md](https://github.com/Nexace/furrowly/blob/main/docs/install.md#the-two-models-download-after-install-and-the-worker).

