.PHONY: help update up down restart logs ps config

MATRIX_COMPOSE_FILE := deploy/docker-compose.yml
MATRIX_COMPOSE_PROJECT ?= celesteai
MATRIX_ENV_FILE ?= .env
MATRIX_COMPOSE := docker compose -p $(MATRIX_COMPOSE_PROJECT) --env-file $(MATRIX_ENV_FILE) -f $(MATRIX_COMPOSE_FILE)

help:
	@printf "%s\n" \
		"Available targets:" \
		"  make update  - pull latest code, image, and restart containers" \
		"  make up      - start or update containers in background" \
		"  make down    - stop and remove containers" \
		"  make restart - restart the deployment" \
		"  make logs    - follow homeserver logs" \
		"  make ps      - show container status" \
		"  make config  - validate rendered compose config"

update:
	git pull
	$(MATRIX_COMPOSE) pull
	$(MATRIX_COMPOSE) up -d
	$(MATRIX_COMPOSE) logs -f --tail=100

up:
	$(MATRIX_COMPOSE) up -d

down:
	$(MATRIX_COMPOSE) down

restart:
	$(MATRIX_COMPOSE) up -d
	$(MATRIX_COMPOSE) logs -f --tail=100

logs:
	$(MATRIX_COMPOSE) logs -f --tail=300

ps:
	$(MATRIX_COMPOSE) ps

config:
	$(MATRIX_COMPOSE) config
