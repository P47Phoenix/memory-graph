# Build the example.
CC ?= cc
CFLAGS := -O2 -Wall \
          -Wextra
SRC = main.c util.c
OBJ = $(SRC:.c=.o)
export PREFIX ::= /usr/local
override LDLIBS += -lm
GIT_REV != git rev-parse --short HEAD

.PHONY: all clean install

all: app

app: $(OBJ) | build
	$(CC) $(CFLAGS) -o $@ $^ $(LDLIBS)
	@echo "Built: $@"

%.o: %.c config.h
	$(CC) $(CFLAGS) -c $< -o $@

ifeq ($(OS),Windows_NT)
  EXE = .exe
else
  EXE =
endif

debug: CFLAGS += -g
debug: all

install:: app
	install -m 755 app $(PREFIX)/bin/app # copy it

define HELP_TEXT
targets: all clean install
  all: builds everything
endef

clean:
	rm -f $(OBJ) app

-include $(SRC:.c=.d) local.mk
