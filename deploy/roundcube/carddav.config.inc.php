<?php

// RCMCardDAV settings for Roundcube against Radicale on the same host.
// Install the plugin (https://github.com/mstilkerich/rcmcarddav, see
// docs/install.md), then put this file at
// <roundcube>/plugins/carddav/config.inc.php.
//
// Users log in to Radicale with their Roundcube (mail) login, so their
// address books, including the "Contacts" one rustsync creates for phones,
// show up in Roundcube without any setup.

// Users can't add other CardDAV accounts; the server's one is enough.
$prefs['_GLOBAL']['fixed'] = true;
$prefs['_GLOBAL']['loglevel'] = \Psr\Log\LogLevel::WARNING;
$prefs['_GLOBAL']['loglevel_http'] = \Psr\Log\LogLevel::ERROR;

$prefs['radicale'] = [
    'accountname' => 'Contacts',
    'username' => '%u',
    'password' => '%p',
    'discovery_url' => 'http://127.0.0.1:5232/',
    'rediscover_time' => '1:00',
    'preemptive_basic_auth' => true,
    'hide' => false,

    'name' => '%N',
    'active' => true,
    'readonly' => false,
    // Changes made on a phone show up in Roundcube after at most this long.
    'refresh_time' => '0:05',
    'use_categories' => true,
    'fixed' => ['username', 'password', 'discovery_url'],
];

// Use the default address book for "collected recipients", so addresses
// Roundcube collects also reach the phones. Uncomment if wanted.
// $prefs['_GLOBAL']['collected_recipients'] = [
//     'preset' => 'radicale',
//     'matchname' => '/^Contacts$/',
// ];
