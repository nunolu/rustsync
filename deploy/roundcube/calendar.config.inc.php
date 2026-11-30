<?php

// Calendar plugin settings for Roundcube against Radicale on the same host.
// The plugin is Kolab's (https://git.kolab.org/diffusion/RPK/, plugins
// calendar, libcalendaring and libkolab; see docs/install.md). Put this
// file at <roundcube>/plugins/calendar/config.inc.php.
//
// The caldav driver logs in with the Roundcube login, finds the user's
// calendars through current-user-principal and shows the "Calendar" one
// rustsync creates for phones. Not yet tested against Radicale: check that
// events made in Roundcube reach a phone and back before relying on it.

$config['calendar_driver'] = 'caldav';
$config['calendar_caldav_server'] = 'http://127.0.0.1:5232';

$config['calendar_default_view'] = 'agendaWeek';
$config['calendar_first_day'] = 1;
$config['calendar_contact_birthdays'] = false;
