ARG SWE_IMAGE=python:3.12-slim
FROM python:3.12-slim AS runtime
ENV UV_PYTHON_INSTALL_DIR=/opt/hrns-benchmark/python
RUN pip install --no-cache-dir uv==0.9.15 && uv python install 3.12.12 && uv venv --python 3.12.12 /opt/hrns-benchmark/venv
COPY . /tmp/hrns-build-context
ARG HRNS_INSTALL_SPEC
ARG BENCHMARK_BUILD_ID
RUN test -n "$BENCHMARK_BUILD_ID" && test -n "$HRNS_INSTALL_SPEC" \
    && case "$HRNS_INSTALL_SPEC" in \
        *git+*) apt-get update && apt-get install -y --no-install-recommends git && rm -rf /var/lib/apt/lists/* ;; \
    esac \
    && uv pip install --no-cache --index-url https://pypi.org/simple \
        --python /opt/hrns-benchmark/venv/bin/python "$HRNS_INSTALL_SPEC" \
    && rm -rf /tmp/hrns-build-context

FROM ${SWE_IMAGE}
COPY --from=runtime /opt/hrns-benchmark /opt/hrns-benchmark
