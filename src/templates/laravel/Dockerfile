FROM php:8.5-fpm-alpine

# System deps. OPcache is compiled into PHP since 8.5: there is no extension to install.
RUN apk add --no-cache \
    bash curl git zip unzip \
    libpng-dev libjpeg-turbo-dev freetype-dev \
    nodejs npm \
    autoconf g++ make \
    && docker-php-ext-configure gd --with-freetype --with-jpeg \
    && docker-php-ext-install \
       pdo pdo_mysql bcmath gd pcntl

# Redis PHP extension
RUN pecl install redis && docker-php-ext-enable redis \
    && apk del autoconf g++ make

# pnpm (for Vite)
RUN npm install -g pnpm@12

# Composer
COPY --from=composer:2 /usr/bin/composer /usr/bin/composer

WORKDIR /var/www/html

COPY docker-entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh

ENTRYPOINT ["entrypoint.sh"]
CMD ["php-fpm"]
