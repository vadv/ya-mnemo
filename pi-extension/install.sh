#!/bin/sh
# Установка переехала в CLI: файлы расширения зашиты в бинарник mnemo,
# банк и ключ готовятся через API, конфиг .pi/mnemo.json пишется сам.
# usage: sh install.sh BANK  ->  mnemo install-ext BANK
exec mnemo install-ext "$@"
