.PHONY: help
help: makefile
	@tail -n +4 makefile | grep ".PHONY"


# Sync the sources to the server in config.env, build, and (re)start it.
.PHONY: deploy
deploy:
	./deploy.sh deploy


# Manage the accounts, e.g. ARGS="add dad", ARGS=list
.PHONY: user
user:
	./deploy.sh user $(ARGS)


# Upload a snapshot of the local database (FORCE=1 replaces playlists and
# accounts).
.PHONY: seed-db
seed-db:
	./deploy.sh seed-db


.PHONY: status
status:
	./deploy.sh status


.PHONY: logs
logs:
	./deploy.sh logs


.PHONY: test
test:
	bash -n deploy.sh entrypoint.sh
	shellcheck deploy.sh entrypoint.sh
