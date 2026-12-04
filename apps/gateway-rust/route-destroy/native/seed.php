<?php

use App\Domain\Routes\NativeRoutePublicationInput;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Project;
use App\Models\Route;

require getcwd().'/vendor/autoload.php';
$app = require getcwd().'/bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
$dir = getenv('ORBIT_HOME');
$node = Node::findOrFail(2);
$public = explode(' ', trim(file_get_contents("$dir/keys/fixture-ssh.pub")));
Node::withoutEvents(function () use ($node, $public) {
    $node->update(['user' => 'orbit', 'architecture'=>'x86_64', 'tld'=>'rd.test',
        'ssh_host_key_type'=>$public[0], 'ssh_host_key'=>$public[1]]);
    Node::findOrFail(1)->update(['wireguard_ip'=>'10.231.0.1','user'=>'orbit', 'architecture'=>'x86_64',
        'ssh_host_key_type'=>$public[0], 'ssh_host_key'=>$public[1]]);
});
foreach ([[1, 'swamp'], [2, 'vpn'], [2, 'app-dev']] as [$id, $role]) {
    Node::findOrFail($id)->roles()->create(['role'=>$role, 'status'=>'active']);
}
$project = Project::create(['name'=>'destroy-proof', 'slug'=>'destroy-proof', 'type'=>'generic',
    'repository_url'=>'https://example.invalid/proof.git', 'default_branch'=>'main','root'=>'public']);
$instance = Instance::create(['node_id'=>2, 'project_id'=>$project->id,'name'=>'proof',
    'checkout_path'=>'/srv/rd-proof','status'=>'source_resolved']);
foreach ([['sibling.withdraw.test', null], ['secondary.withdraw.test', 'secondary']] as [$domain, $webRoot]) {
    $route = Route::create(['node_id'=>2, 'kind'=>'app','project_id'=>$project->id, 'domain'=>$domain,
        'provenance'=>'explicit','publication'=>'private','web_root'=>$webRoot,'status'=>'pending']);
    $route->targets()->create(['instance_id'=>$instance->id,'position'=>0]);
    $route->update(['sites_published'=>true,'status'=>'active']);
}
$instance->update(['status'=>'active']);
$state = app(NativeRoutePublicationInput::class)->snapshot($node->fresh(), app(DevelopmentSiteRepository::class)->all(), true);
foreach (['Caddyfile'=>$state['caddy']['content'],'records'=>$state['dns']['records'],'catalog'=>$state['dns']['catalog']] as $file=>$bytes) {
    file_put_contents("$dir/$file", $bytes);
}

