FROM python:3.13.5-alpine3.22@sha256:37b14db89f587f9eaa890e4a442a3fe55db452b69cca1403cc730bd0fbdc8aaf
WORKDIR /srv
COPY server.py /srv/server.py
USER 65534:65534
EXPOSE 8080
ENTRYPOINT ["python", "/srv/server.py"]
