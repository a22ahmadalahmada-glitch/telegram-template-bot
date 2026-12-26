FROM python:3.13-slim
RUN apt-get update && apt-get install -y --no-install-recommends poppler-utils ffmpeg fonts-noto-core \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt
COPY *.py .
ENV DATA_DIR=/data
VOLUME /data
CMD ["python", "bot.py"]
