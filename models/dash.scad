height=62.83;
width=95.0;
riser_offset=5.0;
riser_height=4.75;
riser_radius = 5.8/2;
riser_bite=1.5;
screw_clearance = 7.2 /2;
sd_slot_start = 32;
sd_slot_end = 47;
sd_slot_height = 3.2;
horizontal_edge=2;
vertical_edge=4;
clearance = 20;

depth=42;
angle_deg=10;

$fn=24;

module roundedcube(size = [1, 1, 1], center = false, radius = 0.5, apply_to = "all") {
    // More information: https://danielupshaw.com/openscad-rounded-corners/
	// If single value, convert to [x, y, z] vector
	size = (size[0] == undef) ? [size, size, size] : size;

	translate_min = radius;
	translate_xmax = size[0] - radius;
	translate_ymax = size[1] - radius;
	translate_zmax = size[2] - radius;

	diameter = radius * 2;

	obj_translate = (center == false) ?
		[0, 0, 0] : [
			-(size[0] / 2),
			-(size[1] / 2),
			-(size[2] / 2)
		];

	translate(v = obj_translate) {
		hull() {
			for (translate_x = [translate_min, translate_xmax]) {
				x_at = (translate_x == translate_min) ? "min" : "max";
				for (translate_y = [translate_min, translate_ymax]) {
					y_at = (translate_y == translate_min) ? "min" : "max";
					for (translate_z = [translate_min, translate_zmax]) {
						z_at = (translate_z == translate_min) ? "min" : "max";

						translate(v = [translate_x, translate_y, translate_z])
						if (
							(apply_to == "all") ||
							(apply_to == "xmin" && x_at == "min") || (apply_to == "xmax" && x_at == "max") ||
							(apply_to == "ymin" && y_at == "min") || (apply_to == "ymax" && y_at == "max") ||
							(apply_to == "zmin" && z_at == "min") || (apply_to == "zmax" && z_at == "max")
						) {
							sphere(r = radius);
						} else {
							rotate = 
								(apply_to == "xmin" || apply_to == "xmax" || apply_to == "x") ? [0, 90, 0] : (
								(apply_to == "ymin" || apply_to == "ymax" || apply_to == "y") ? [90, 90, 0] :
								[0, 0, 0]
							);
							rotate(a = rotate)
							cylinder(h = diameter, r = radius, center = true);
						}
					}
				}
			}
		}
	}
}

module boxy() {
    difference() {
        roundedcube([width, height, depth], radius=2, apply_to="zmin");

        // Cut out a wedge to angle upwards
        translate([0, -height+4, 0]) {
            rotate([angle_deg, 0, 0]) {
              translate([-width,0, -depth]) {
              cube([width*3, height, 3*depth]);
              }
            }
        }
        
        // Hole for usb
        translate([77, 32, 0]) {
            cylinder(r=12, h=20);
        }
        
        // Cut for the main body of the display
        translate([vertical_edge, horizontal_edge, depth-clearance]) {
            difference() {
                cube([width - vertical_edge*2, height-horizontal_edge*2, clearance+0.01]);
                
                translate([-vertical_edge, -horizontal_edge, 0]) {
                    translate([riser_offset, riser_offset, 0]) {
                        cylinder(r = screw_clearance+1, h = clearance - riser_height);
                    }
                    translate([width - riser_offset, height - riser_offset, 0]) {
                        cylinder(r = screw_clearance+1, h = clearance - riser_height);
                    }
                    translate([riser_offset, height - riser_offset, 0]) {
                        cylinder(r = screw_clearance+1, h = clearance - riser_height);
                    }
                    translate([width - riser_offset, riser_offset, 0]) {
                        cylinder(r = screw_clearance+1, h = clearance - riser_height);
                    }
                }
                
            }
        }
        
        // Cut out for sd card slot
        translate([sd_slot_start, -0.01, depth-sd_slot_height]) {
            cube([sd_slot_end - sd_slot_start, 10, sd_slot_height+0.01]);
        }
        
        translate([vertical_edge, horizontal_edge+8, 2]) {
            difference() {
                cube([width - vertical_edge*2, height-horizontal_edge*2-10, clearance+0.01 + 10]);
                
                translate([-vertical_edge, -(horizontal_edge+8), -3]) {
                    
                    translate([width - riser_offset, height - riser_offset, 0]) {
                        cylinder(r = screw_clearance+1, h = clearance - riser_height+200);
                    }
                    translate([riser_offset, height - riser_offset, 0]) {
                        cylinder(r = screw_clearance+1, h = clearance - riser_height+200);
                    }
                }
            }
        }
        
        translate([riser_offset, riser_offset, 0]) {
            // Cut for the screw holes (all the way through)
            cylinder(r = 1.2, h=depth+0.01);
            // Space for the riser
            translate([0,0,depth-riser_height]) {
                cylinder(r = riser_radius, h=riser_height+0.01);
            }
            // Space for the screw
            cylinder(r = screw_clearance, h = depth - riser_height - riser_bite);
        }
        translate([width - riser_offset, height - riser_offset, 0]) {
            cylinder(r = 1.2, h=depth+0.01);
            translate([0,0,depth-riser_height]) {
                cylinder(r = riser_radius, h=riser_height+0.01);
            }
            cylinder(r = screw_clearance, h = depth - riser_height - riser_bite);
        }
        translate([riser_offset, height - riser_offset, 0]) {
            cylinder(r = 1.2, h=depth+0.01);
            translate([0,0,depth-riser_height]) {
                cylinder(r = riser_radius, h=riser_height+0.01);
            }
            cylinder(r = screw_clearance, h = depth - riser_height - riser_bite);
        }
        translate([width - riser_offset, riser_offset, 0]) {
            cylinder(r = 1.2, h=depth+0.01);
            translate([0,0,depth-riser_height]) {
                cylinder(r = riser_radius, h=riser_height+0.01);
            }
            cylinder(r = screw_clearance, h = depth - riser_height - riser_bite);
        }
    }
}


boxy();