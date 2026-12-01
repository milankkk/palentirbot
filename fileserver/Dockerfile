FROM python:3.12-slim

WORKDIR /app

RUN apt-get update && \
    apt-get install -y --no-install-recommends ffmpeg && \
    rm -rf /var/lib/apt/lists/*

RUN pip install --no-cache-dir "flask>=3.0,<4" "gunicorn>=22,<24" "werkzeug>=3.0,<4"

RUN useradd -r -u 1000 -m appuser && mkdir -p /app/replays /uploads

COPY upload.py /app/upload.py
RUN chown -R appuser:appuser /app /uploads

USER appuser

EXPOSE 5555

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD python3 -c "import os, urllib.request; urllib.request.urlopen(f'http://127.0.0.1:{os.environ.get(\"UPLOAD_PORT\", \"5555\")}/health', timeout=3)" || exit 1

CMD ["sh", "-c", "exec gunicorn -w 1 --threads 8 -b 0.0.0.0:${UPLOAD_PORT:-5555} --timeout 600 upload:app"]
