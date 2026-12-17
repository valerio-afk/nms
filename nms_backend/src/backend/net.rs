
use anyhow::{anyhow, Error};
use configparser::ini::Ini;
use crate::backend::msg::{ErrorMessages, StatusMessage};
use crate::backend::{propagate_error, HTTPMessage};
use crate::cmdl::coreutils::{Cat, MV};
use crate::cmdl::net::{NMCLIDevice, NMCLIConnection};
use crate::cmdl::{Executable, CmdConfig};
use ipnet::{Ipv4Net, Ipv6Net};
use regex::{Regex, Captures};
use serde::{Serialize, Deserialize, Serializer, Deserializer};
use std::collections::HashMap;
use std::env::temp_dir;
use std::fs::File;
use std::io::{Write};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use crate::backend::config::CfgDynDNS;
use crate::cmdl::systemd::{Systemctl, SystemctlAction};

const WIREGUARD_CONF:&'static str = "/etc/wireguard/wg0.conf";
pub const VPN_PUBLIC_KEY:&'static str = "/root/vpn_public.key";
pub const VPN_PRIVATE_KEY:&'static str = "/root/vpn_private.key";
const IFACE_TYPE_TO_SKIP: [&'static str;2] = ["loopback","bridge"];

#[derive(Debug)]
pub enum Host
{
    IPv4(Ipv4Addr),
    IPv6(Ipv6Addr),
    Name(String)
}

impl Serialize for Host 
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self 
        {
            Host::IPv4(addr) => serializer.serialize_str(&addr.to_string()),
            Host::IPv6(addr) => serializer.serialize_str(&addr.to_string()),
            Host::Name(name) => serializer.serialize_str(name),
        }
    }
}

impl<'de> Deserialize<'de> for Host 
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;

        if let Ok(addr) = s.parse::<Ipv4Addr>() 
        {
            Ok(Host::IPv4(addr))
        } 
        else if let Ok(addr) = s.parse::<Ipv6Addr>() 
        {
            Ok(Host::IPv6(addr))
        } 
        else 
        {
            Ok(Host::Name(s))
        }
    }
}

#[derive(Debug,Serialize,Deserialize)]
pub struct IPv4
{
    pub dynamic: bool,
    pub address: Option<Ipv4Addr>,
    pub netmask: Option<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
    pub dns: Vec<Host>
}

impl Default for IPv4
{
    fn default() -> Self 
    {
        IPv4 
        { 
            dynamic: false, 
            address: None,
            netmask: None,
            gateway: None,
            dns: vec![]
        }    
    }
}

#[derive(Debug,Serialize,Deserialize)]
pub struct IPv6
{
    enabled: bool,
    dynamic: bool,
    address: Option<Ipv6Addr>,
    netmask: Option<Ipv6Addr>,
    gateway: Option<Ipv6Addr>,
    
    dns: Vec<Host>
}

impl Default for IPv6
{
    fn default() -> Self 
    {
        IPv6 
        {
            enabled: false, 
            dynamic: false, 
            address: None,
            netmask: None,
            gateway: None,
            dns: vec![]
        }    
    }
}

#[derive(Debug,Serialize,Deserialize, PartialEq, Eq)]
#[serde(rename_all="lowercase")]
pub enum IfaceType
{
    ETHERNET,
    WIFI,
    VPN,
    UNKNOWN
}

#[derive(Debug,Serialize,Deserialize)]
pub struct NetworkInterface
{
    pub name: String,
    pub enabled: bool,
    pub ipv4: Option<IPv4>,
    pub ipv6: Option<IPv6>,
    pub network_name: String,

    #[serde(rename="type")]
    pub iface_type: IfaceType,
    pub has_profile:bool,
    pub ap:Option<bool>    
}

#[derive(Debug,Serialize,Deserialize)]
pub struct WifiNetwork
{
    pub connected: bool,
    pub bssid: String,
    pub ssid: Option<String>,
    pub strength: i32,
    pub security: Option<String>
}


pub async fn get_network_ifaces() -> Vec<NetworkInterface>
{
    let mut ifaces: Vec<NetworkInterface> = Vec::new();
    let nmcli_dev_output = NMCLIDevice("status", None, CmdConfig::Empty).run().await;

    if let Ok(r) = nmcli_dev_output && let Some(output) = r && (output.exit_code==0)
    {
        for l in output.stdout.lines().map(|s| s.split(":").collect::<Vec<&str>>())
        {
            
            if l.len() != 4 { continue; }
            let iface = l[0].trim();
            let tpe = l[1].trim();
            let state = l[2].trim();
            let connection = l[3].trim();


            if IFACE_TYPE_TO_SKIP.contains(&tpe) || state.contains("unmanaged") { continue; }

            let mut hotspot:Option<bool> = None;

            let iface_type:IfaceType = match tpe
            {
                "ethernet" => IfaceType::ETHERNET,
                "wifi" => {
                    hotspot = Some(if connection.contains("Hotspot") {true} else {false});
                    IfaceType::WIFI
                }
                _ => continue
            };

            let iface_enabled:bool = if state.starts_with("connected") {true} else {false};
            let mut ipv4_info:Option<IPv4> = None;
            let mut ipv6_info:Option<IPv6> = None;
            let mut has_profile = false;

            

            if iface_enabled
            {
                let args:Option<&[&str]> = Some(&[connection]);
                let nmcli_conn_output = NMCLIConnection("show", args, CmdConfig::Empty).run().await;

                if let Ok(r) = nmcli_conn_output && let Some(output2) = r && (output2.exit_code==0)
                {
                    
                    ipv4_info = Some(IPv4::default());
                    ipv6_info = Some(IPv6::default());
                    has_profile = true;

                    for line in output2.stdout.lines()
                    {
                        
                        let tok = line.splitn(2,':').collect::<Vec<&str>>();

                        if tok.len() == 0 { continue; }

                        let property = tok[0].trim();
                        let value = if tok.len() == 2 {Some(tok[1].trim())} else {None};

                        match property
                        {
                            "ipv4.method" => if let Some(v) = value && (v!="manual") {ipv4_info.as_mut().map(|v| v.dynamic=true);}
                            "ipv4.addresses" => if let Some(v)  = value && (v.len()>0)
                                {
                                    if let Ok(ip) = v.parse::<Ipv4Net>()
                                    {
                                        ipv4_info.as_mut().map(|v| {
                                            v.address = Some(ip.addr());
                                            v.netmask = Some(ip.netmask());
                                        });
                                    }
                                }
                            
                            "ipv4.gateway" => if let Some(v) = value && (v.len()>0)
                                {
                                    if let Ok(gateway) = v.parse::<Ipv4Addr>()
                                    {
                                        ipv4_info.as_mut().map(|v| v.gateway=Some(gateway));
                                    }
                                }
                            "ipv4.dns" => if let Some(v) = value
                            {
                                let mut dns_addr:Vec<Host> = Vec::new();

                                for addr in v.split(",")
                                {
                                    if let Ok(dns_ip) = addr.parse::<Ipv4Addr>()
                                    {
                                        dns_addr.push(Host::IPv4(dns_ip));
                                    }
                                    else if addr.len() > 0
                                    {
                                        dns_addr.push(Host::Name(addr.to_string()));
                                    }
                                }

                                ipv4_info.as_mut().map(|v| v.dns=dns_addr);
                            }
                            "ipv6.method" => if let Some(v) = value
                            {
                                if v!="manual" {ipv6_info.as_mut().map(|v| v.dynamic=true);}
                                if (v!="disabled") || (v!="ignore") {ipv6_info.as_mut().map(|v| v.enabled=true);}

                            }
                            "IP6.ADDRESS[1]" => if let Some(v) = value && (v.len()>0)
                            {
                                let ip6 = v.parse::<Ipv6Net>();
                                if let Ok(ip) = ip6
                                {
                                    ipv6_info.as_mut().map(|v| {
                                        v.address = Some(ip.addr());
                                        v.netmask = Some(ip.netmask());
                                    });
                                }
                            }
                            "IP6.GATEWAY" => if let Some(v) = value && (v.len()>0)
                            {
                                if let Ok(gateway) = v.parse::<Ipv6Addr>()
                                {
                                    ipv6_info.as_mut().map(|v| v.gateway=Some(gateway));
                                }

                            } 
                            "ipv6.dns" => if let Some(v) = value
                            {
                                let mut dns_addr:Vec<Host> = Vec::new();

                                for addr in v.split(",")
                                {
                                    if let Ok(dns_ip) = addr.parse::<Ipv6Addr>()
                                    {
                                        dns_addr.push(Host::IPv6(dns_ip));
                                    }
                                    else if addr.len() > 0
                                    {
                                        dns_addr.push(Host::Name(addr.to_string()));
                                    }
                                }

                                ipv6_info.as_mut().map(|v| v.dns=dns_addr);
                            }
                            _ => if let Some(v) = value && (v.contains("="))
                            {
                                let tok = v.split("=").collect::<Vec<&str>>();
                                if tok.len() == 2
                                {
                                    let sub_property = tok[0].trim();
                                    let sub_value = tok[1].trim();

                                    match sub_property
                                    {
                                        "ip_address" => if let Ok(ip) = sub_value.parse::<Ipv4Addr>()
                                        {
                                            ipv4_info.as_mut().map(|v| v.address = Some(ip));
                                        }
                                        "subnet_mask" => if let Ok(ip) = sub_value.parse::<Ipv4Addr>()
                                        {
                                            ipv4_info.as_mut().map(|v| v.netmask = Some(ip));
                                        }
                                        "domain_name_servers" => if let Ok(ip) = sub_value.parse::<Ipv4Addr>()
                                        {
                                            ipv4_info.as_mut().map(|v| v.dns.push(Host::IPv4(ip)));
                                        }
                                        "routers" => if let Ok(ip) = sub_value.parse::<Ipv4Addr>()
                                        {
                                            ipv4_info.as_mut().map(|x| x.gateway = Some(ip));
                                        }
                                        _ => ()
                                    }
                                }
                            }
                        }
                    }
                }
            }


            ifaces.push(NetworkInterface { 
                name: iface.to_string(), 
                enabled: iface_enabled, 
                ipv4: ipv4_info, 
                ipv6: ipv6_info, 
                network_name: connection.to_string(), 
                iface_type,
                has_profile,
                ap: hotspot 
            });

        }
    }

    ifaces

}

pub async fn read_wireguard_config_file() -> Result<Ini, HTTPMessage>
{
    let output = Cat(
        Some(WIREGUARD_CONF.to_string()),
        CmdConfig::default()
    ).run()
    .await
    .map_err(|e| propagate_error(ErrorMessages::E_NET_VPN_CONF,e))?
    .ok_or_else(|| ErrorMessages::E_NET_VPN_CONF.wrap_with_status_code(None))?;


    let re = Regex::new(r"\[(.*?)\]").map_err(|e| propagate_error(ErrorMessages::E_NET_VPN_CONF,e))?;

    let mut counts: HashMap<String,u32> = HashMap::new();

    let cfg = re.replace_all(&output.stdout,|c:&Captures|
    {
        let name = c[1].to_string();
        if let Some(v) = counts.get(&name) { counts.insert(name.clone(), v+1); }
        else { counts.insert(name.clone(), 1); }

        if name.to_lowercase() == "peer" { format!("[{}@{}]",name,counts.get(&name).unwrap()) }
        else { format!("[{}]",name) }
    });

    let mut cfg_parser = Ini::new();
    cfg_parser.read(cfg.to_string()).map_err(|e| propagate_error(ErrorMessages::E_NET_VPN_CONF,Error::msg(e)))?;

    Ok(cfg_parser)
}

pub async fn write_wireguard_config_file(cfg:Ini) -> Result<(),HTTPMessage>
{
    let mut cfg_content = cfg.writes();

    let re = Regex::new(r"\[([^\]@]+)@\d+\]").map_err(|e| propagate_error(ErrorMessages::E_NET_VPN_CONF,e))?;
    cfg_content = re.replace_all(&cfg_content,"[$1]").to_string();

    let mut tmp_fullpath = temp_dir();
    tmp_fullpath.push("wg0.conf.tmp");

    let mut handle = File::create(&tmp_fullpath)
        .map_err(|e| propagate_error(ErrorMessages::E_NET_VPN_CONF,e))?;

    handle.write_all(cfg_content.as_bytes())
        .map_err(|e| propagate_error(ErrorMessages::E_NET_VPN_CONF,e))?;

    MV(tmp_fullpath.to_str().unwrap(),WIREGUARD_CONF,CmdConfig::default())
        .run()
        .await
        .map_err(|e| propagate_error(ErrorMessages::E_NET_VPN_CONF,e))?;

    Ok(())
}

pub async fn flush_ddclient_cfg(providers:Vec<CfgDynDNS>, delay:u64, unit:&String) -> Result<(), Error>
{
    let mut cfg = String::new();
    cfg.push_str(format!("daemon={}\n",delay*60).as_str());
    cfg.push_str("pid=/var/run/ddclient.pid\n");
    cfg.push_str("use=web, web=ipify-ipv4\n");
    cfg.push_str("syslog=yes\n");
    cfg.push_str("verbose=yes\n");

    for p in providers.iter().filter(|p| p.enabled)
    {
        cfg.push_str(format!("\nprotocol={}\n",p.protocol).as_str());
        if let Some(server)   = &p.server   { cfg.push_str(format!("server={}\n",server).as_str()); }
        if let Some(username) = &p.username { cfg.push_str(format!("login={}\n",username).as_str()); }
        if let Some(password) = &p.password { cfg.push_str(format!("password={}\n",password).as_str()); }
        if let Some(hostname) = &p.hostname { cfg.push_str(format!("{}\n",hostname).as_str()); }
    }

    let ddclient_cfg_fname = "ddclient.conf";

    let mut tmp_fullpath = temp_dir();
    tmp_fullpath.push(ddclient_cfg_fname);

    let mut dst_fullpath = PathBuf::from("/etc");
    dst_fullpath.push(ddclient_cfg_fname);

    let mut handle = File::create(&tmp_fullpath)
        .map_err(|e| anyhow!("Unable to create temp file {}: {}", tmp_fullpath.to_str().unwrap(),e.to_string()))?;

    handle.write_all(cfg.as_bytes())
        .map_err(|e| anyhow!("Unable to write temp file {}: {}", tmp_fullpath.to_str().unwrap(),e.to_string()))?;

    MV(tmp_fullpath.to_str().unwrap(),dst_fullpath.to_str().unwrap(),CmdConfig::default())
        .run()
        .await
        .map_err(|e| anyhow!("Unable to write move file {}: {}", tmp_fullpath.to_str().unwrap(),e.to_string()))?;

    Systemctl(&unit,SystemctlAction::Restart,false,CmdConfig::default())
        .run()
        .await
        .map_err(|e| anyhow!("Unable to write restart {}: {}", unit,e.to_string()))?;

    Ok(())
}

pub async fn get_wifi_networks(iface:&str) -> Result<Vec<WifiNetwork>,Error>
{
    fn split_network(network: &str) -> Vec<&str> {
        let mut fields = Vec::new();
        let mut start = 0;

        for (i, c) in network.char_indices() {
            if c == ':' {
                let escaped = i > 0 && network.as_bytes()[i - 1] == b'\\';

                if !escaped {
                    fields.push(&network[start..i]);
                    start = i + 1;
                }
            }
        }

        fields.push(&network[start..]);
        fields
    }

    let cmd = NMCLIDevice(
        "wifi",
        Some(&vec!["list","ifname",iface]),
        CmdConfig::default()
    )
    .run()
    .await
    .map_err(|e| anyhow!("Unable to list networks: {}", e))?
    .ok_or_else(|| anyhow!("Unable to list networks"))?;


    let mut networks:Vec<WifiNetwork> = vec![];

    for l in cmd.stdout.lines()
    {
        let ntw = split_network(l);

        if ntw.len()==9
        {
            let [
            in_use,
            bssid,
            ssid,
            _,
            _,
            _,
            _,
            bars,
            security,
            ] = ntw.as_slice()
            else{ unreachable!(); };

            let actual_ssid = {
                let x = ssid.trim();
                if x.len() > 0 {Some(x.to_string())} else { None }
            };

            let actual_security = {
                let x = security.trim();
                if security.len() > 0 {Some(x.to_string())} else { None }
            };

            networks.push(WifiNetwork{
                connected: in_use.trim().len()>0,
                bssid: bssid.to_string(),
                ssid: actual_ssid,
                strength: 4 - bars.chars().filter(|c| *c=='*').collect::<Vec<char>>().len() as i32,
                security: actual_security,
            });
        }
    }

    Ok(networks)
}