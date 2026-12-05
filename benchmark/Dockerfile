ARG SWE_IMAGE=python:3.12-slim
FROM python:3.12-slim AS runtime
ENV UV_PYTHON_INSTALL_DIR=/opt/hrns-benchmark/python
RUN pip install --no-cache-dir uv==0.9.15 && uv python install 3.12.12 && uv venv --python 3.12.12 /opt/hrns-benchmark/venv
ARG HRNS_VERSION
ARG BENCHMARK_BUILD_ID
RUN test -n "$BENCHMARK_BUILD_ID" \
    && uv pip install --no-cache --index-url https://pypi.org/simple \
        --python /opt/hrns-benchmark/venv/bin/python "hrns==$HRNS_VERSION"

FROM ${SWE_IMAGE}
COPY --from=runtime /opt/hrns-benchmark /opt/hrns-benchmark
