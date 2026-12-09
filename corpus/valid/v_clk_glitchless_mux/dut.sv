module v_clk_glitchless_mux (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic sel_in,
    input  logic d_in,
    output logic q_out
);
    logic sel_a_pos, en_a, en_b;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) sel_a_pos <= 1'b0;
        else        sel_a_pos <= sel_in;
    end

    always_ff @(negedge clk_a or negedge rst_n) begin
        if (!rst_n) en_a <= 1'b1;
        else        en_a <= ~sel_in & ~en_b;
    end

    always_ff @(negedge clk_b or negedge rst_n) begin
        if (!rst_n) en_b <= 1'b0;
        else        en_b <= sel_in & ~en_a;
    end

    wire gclk = (clk_a & en_a) | (clk_b & en_b); //@mut site=clk_mux id=gclk clk_a=clk_a clk_b=clk_b bad_en=sel_a_pos sel=sel_in

    always_ff @(posedge gclk or negedge rst_n) begin
        if (!rst_n) q_out <= 1'b0;
        else        q_out <= d_in;
    end
endmodule
